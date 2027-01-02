//! Read the small set of fields used by the world browser without exposing arbitrary NBT.
use super::{AppState, component, inspect, metadata};
use anyhow::{Context, Result, ensure};
use flate2::read::GzDecoder;
use serde::Serialize;
use std::{fs::File, io::Read, path::Path};

const LIMIT: u64 = 16 * 1024 * 1024;

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorldInfo {
    name: Option<String>,
    version: Option<String>,
    mode: Option<i32>,
    last_played: Option<i64>,
    hardcore: bool,
}

#[derive(Clone, Copy)]
enum Scope {
    Root,
    Data,
    Version,
    Skip,
}

struct Reader<'a> {
    bytes: &'a [u8],
    remaining: usize,
    has_data: bool,
    info: WorldInfo,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (value, rest) = self
            .bytes
            .split_at_checked(n)
            .context("level.dat 数据不完整")?;
        self.bytes = rest;
        Ok(value)
    }

    fn number(&mut self) -> Result<i32> {
        Ok(i32::from_be_bytes(self.take(4)?.try_into()?))
    }

    fn string(&mut self) -> Result<&'a [u8]> {
        let len = u16::from_be_bytes(self.take(2)?.try_into()?);
        self.take(len as usize)
    }

    fn label(&mut self) -> Result<String> {
        let raw = self.string()?;
        Ok(cesu8::from_java_cesu8(raw)
            .context("世界名称编码无效")?
            .chars()
            .filter(|c| !c.is_control())
            .take(256)
            .collect())
    }

    fn payload(&mut self, kind: u8, scope: Scope, depth: usize) -> Result<()> {
        ensure!(
            depth <= 64 && self.remaining > 0,
            "存档元数据过大或层级过深"
        );
        self.remaining -= 1;
        match kind {
            1..=6 => {
                self.take([0, 1, 2, 4, 8, 4, 8][kind as usize])?;
            }
            7 | 11 | 12 => {
                let len = usize::try_from(self.number()?)?;
                let unit = match kind {
                    7 => 1,
                    11 => 4,
                    _ => 8,
                };
                self.take(len.checked_mul(unit).context("数组长度无效")?)?;
            }
            8 => {
                self.string()?;
            }
            9 => {
                let item = self.take(1)?[0];
                let len = usize::try_from(self.number()?)?;
                ensure!(len <= self.remaining, "存档列表过长");
                for _ in 0..len {
                    self.payload(item, Scope::Skip, depth + 1)?;
                }
            }
            10 => loop {
                let child = self.take(1)?[0];
                if child == 0 {
                    break;
                }
                let key = self.string()?;
                match (scope, child, key) {
                    (Scope::Root, 10, b"Data") => {
                        ensure!(!self.has_data, "level.dat 包含重复的 Data");
                        self.has_data = true;
                        self.payload(10, Scope::Data, depth + 1)?;
                    }
                    (Scope::Data, 10, b"Version") => self.payload(10, Scope::Version, depth + 1)?,
                    (Scope::Version, 8, b"Name") => self.info.version = Some(self.label()?),
                    (Scope::Data, 8, b"LevelName") => self.info.name = Some(self.label()?),
                    (Scope::Data, 3, b"GameType") => self.info.mode = Some(self.number()?),
                    (Scope::Data, 1, b"hardcore") => self.info.hardcore = self.take(1)?[0] != 0,
                    (Scope::Data, 4, b"LastPlayed") => {
                        let time = i64::from_be_bytes(self.take(8)?.try_into()?);
                        self.info.last_played =
                            (1..=253402300799999).contains(&time).then_some(time);
                    }
                    _ => self.payload(child, Scope::Skip, depth + 1)?,
                }
            },
            _ => anyhow::bail!("level.dat 中存在未知类型"),
        }
        Ok(())
    }
}

pub(super) fn read(dir: &Path) -> Result<WorldInfo> {
    let path = inspect(dir, "level.dat")?;
    ensure!(
        metadata(&path)?.is_some_and(|m| m.is_file() && m.len() <= LIMIT),
        "level.dat 缺失或超过 16 MiB"
    );
    let mut bytes = Vec::new();
    GzDecoder::new(File::open(path)?.take(LIMIT))
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .context("level.dat 不是完整的 Java 版 gzip 存档")?;
    ensure!(bytes.len() as u64 <= LIMIT, "存档元数据解压后超过 16 MiB");
    let mut parser = Reader {
        bytes: &bytes,
        remaining: 500_000,
        info: WorldInfo::default(),
        has_data: false,
    };
    ensure!(parser.take(1)? == [10], "level.dat 根标签无效");
    parser.string()?;
    parser.payload(10, Scope::Root, 0)?;
    ensure!(
        parser.has_data && parser.bytes.is_empty(),
        "level.dat 中的世界数据无效"
    );
    Ok(parser.info)
}

#[tauri::command]
pub(crate) async fn world_info(
    state: tauri::State<'_, AppState>,
    instance_id: String,
    world: String,
) -> Result<WorldInfo, String> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || -> Result<WorldInfo> {
        component(&world)?;
        let root = state.instance_by_id(&instance_id)?.game_root;
        let dir = inspect(&root, &format!("saves/{world}"))?;
        ensure!(
            metadata(&dir)?.is_some_and(|m| m.is_dir()),
            "世界目录不可用"
        );
        read(&dir)
    })
    .await
    .map_err(|_| "读取世界信息的任务中断".to_string())?
    .map_err(|e| format!("{e:#}"))
}

#[cfg(test)]
pub(super) fn fixture() -> Vec<u8> {
    use std::io::Write;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder
        .write_all(b"\x0a\0\0\x0a\0\x04Data\x08\0\x09LevelName")
        .unwrap();
    let name = cesu8::to_java_cesu8("苔藓 🌱");
    encoder
        .write_all(&(name.len() as u16).to_be_bytes())
        .unwrap();
    encoder.write_all(&name).unwrap();
    encoder
        .write_all(b"\x09\0\x04list\x03\0\0\0\x01\0\0\0\x05\x03\0\x08GameType\0\0\0\x01")
        .unwrap();
    encoder
        .write_all(b"\x0a\0\x07Version\x08\0\x04Name\0\x061.21.1\0\0\0")
        .unwrap();
    encoder.finish().unwrap()
}

#[cfg(test)]
#[test]
fn world_info_reads_modified_utf8_and_limits_nesting() -> Result<()> {
    use std::fs;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("level.dat");
    let data = fixture();
    fs::write(&path, &data)?;
    let info = read(dir.path())?;
    assert_eq!(info.name.as_deref(), Some("苔藓 🌱"));
    assert_eq!(info.version.as_deref(), Some("1.21.1"));
    assert_eq!(info.mode, Some(1));
    assert_eq!(fs::read(&path)?, data);
    fs::write(&path, &data[..data.len() - 2])?;
    assert!(read(dir.path()).is_err());
    let nested = b"\x0a\0\0".repeat(80);
    let mut parser = Reader {
        bytes: &nested,
        remaining: 500_000,
        info: WorldInfo::default(),
        has_data: false,
    };
    assert!(
        parser
            .payload(10, Scope::Root, 0)
            .unwrap_err()
            .to_string()
            .contains("层级")
    );
    Ok(())
}
