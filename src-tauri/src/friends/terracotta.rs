use super::{Updates, progress};
use flate2::read::GzDecoder;
use reqwest::{Client, Response, redirect::Policy};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use tempfile::{NamedTempFile, TempDir};
use tokio::time::sleep;

const ARCHIVE: &str = "terracotta-0.4.2-windows-x86_64-pkg.tar.gz";
const SOURCES: [&str; 3] = [
    "https://cnb.cool/HMCL-Terracotta/Terracotta/-/releases/download/v0.4.2/",
    "https://github.com/burningtnt/Terracotta/releases/download/v0.4.2/",
    "https://gitee.com/burningtnt/Terracotta/releases/download/v0.4.2/",
];
const SHA256: &str = "07ebe139e3ca5f74576e58b1a96efe59abdfbe148d3f1a49bfdca8b6f70745f0";
const ARCHIVE_BYTES: usize = 8_135_914;
const EXE: &str = "terracotta-0.4.2-windows-x86_64.exe";
const DLL: &str = "VCRUNTIME140.DLL";
const COMPONENT_ERROR: &str = "陶瓦组件准备失败，请检查网络和磁盘空间后重试";
const SERVICE_ERROR: &str = "无法连接本机陶瓦组件，请重试";

pub(super) fn is_invite(value: &str) -> bool {
    if value.len() != 21 || !value.is_ascii() {
        return false;
    }
    let upper = value
        .to_ascii_uppercase()
        .replace('O', "0")
        .replace('I', "1");
    let Some(code) = upper.strip_prefix("U/") else {
        return false;
    };
    // Scaffolding-MC encodes a little-endian base-34 integer with a mod-7 check.
    let mut number = 0u128;
    for (i, byte) in code.bytes().enumerate().rev() {
        if matches!(i, 4 | 9 | 14) {
            if byte != b'-' {
                return false;
            }
            continue;
        }
        let Some(digit) = b"0123456789ABCDEFGHJKLMNPQRSTUVWXYZ"
            .iter()
            .position(|c| *c == byte)
        else {
            return false;
        };
        number = number * 34 + digit as u128;
    }
    number.is_multiple_of(7)
}

fn valid_archive(bytes: &[u8]) -> bool {
    bytes.len() == ARCHIVE_BYTES && hex::encode(Sha256::digest(bytes)) == SHA256
}

async fn bounded_body(mut response: Response, limit: usize) -> anyhow::Result<Vec<u8>> {
    response.error_for_status_ref()?;
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        anyhow::ensure!(data.len() + chunk.len() <= limit);
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}

async fn package(cache: &Path, updates: &Updates) -> anyhow::Result<Vec<u8>> {
    launcher_core::safe_absolute_directory(cache)?;
    let archive = cache.join(ARCHIVE);
    let mut data = Vec::new();
    if let Ok(file) = File::open(&archive) {
        file.take(ARCHIVE_BYTES as u64 + 1).read_to_end(&mut data)?;
        if valid_archive(&data) {
            return Ok(data);
        }
    }
    progress(updates, "正在下载陶瓦联机组件（约 8 MB）…");
    let client = Client::builder()
        .https_only(true)
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(30))
        .build()?;
    for (index, source) in SOURCES.iter().enumerate() {
        if index > 0 {
            progress(updates, "正在切换陶瓦组件下载源…");
        }
        let Ok(response) = client.get(format!("{source}{ARCHIVE}")).send().await else {
            continue;
        };
        let Ok(data) = bounded_body(response, ARCHIVE_BYTES).await else {
            continue;
        };
        if valid_archive(&data) {
            let mut temp = NamedTempFile::new_in(cache)?;
            temp.write_all(&data)?;
            temp.persist(archive)?;
            return Ok(data);
        }
    }
    anyhow::bail!("No verified Terracotta archive available")
}

pub(super) struct Service {
    child: Child,
    directory: TempDir,
    #[cfg(windows)]
    job: Option<std::os::windows::io::OwnedHandle>,
}

#[cfg(windows)]
fn worker_job(child: &Child) -> std::io::Result<std::os::windows::io::OwnedHandle> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    // EasyTier is a grandchild. Keep it in the same private job even if
    // Terracotta crashes before we can request a normal room shutdown.
    // SAFETY: the unnamed job is non-inheritable. The only owned handle is
    // closed by OwnedHandle. Both borrowed handles outlive these calls.
    unsafe {
        let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if handle.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let job = OwnedHandle::from_raw_handle(handle);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            handle,
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&limits).cast(),
            std::mem::size_of_val(&limits) as u32,
        ) == 0
            || AssignProcessToJobObject(handle, child.as_raw_handle()) == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        Ok(job)
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        // Only the private worker spawned below, never another launcher's instance.
        #[cfg(windows)]
        drop(self.job.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
        // Windows may still be releasing the nested helper's mapped DLLs.
        for _ in 0..20 {
            if fs::remove_dir_all(self.directory.path()).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

fn unpack(data: Vec<u8>, cache: &Path) -> anyhow::Result<PathBuf> {
    // Keep the verified binaries at a stable path for Windows Firewall.
    // Only the port file, logs and the worker's private state are temporary.
    let root = launcher_core::safe_absolute_directory(&cache.join("terracotta-0.4.2"))?;
    let mut archive = tar::Archive::new(GzDecoder::new(data.as_slice()));
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?;
        anyhow::ensure!(entry.header().entry_type().is_file());
        anyhow::ensure!(path == Path::new(EXE) || path == Path::new(DLL));
        let target = root.join(path);
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes)?;
        if let Ok(meta) = fs::symlink_metadata(&target) {
            anyhow::ensure!(meta.is_file() && !meta.is_symlink());
            if meta.len() == bytes.len() as u64 && fs::read(&target)? == bytes {
                continue;
            }
        }
        let mut output = NamedTempFile::new_in(&root)?;
        output.write_all(&bytes)?;
        output.persist(target)?;
    }
    Ok(root.join(EXE))
}

fn start_worker(executable: PathBuf) -> anyhow::Result<Service> {
    let directory = tempfile::Builder::new().prefix("moss-friends-").tempdir()?;
    let root = directory.path();
    let mut command = Command::new(executable);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    // v0.4.2's --hmcl starts --hmcl2 and exits. Own the actual headless worker
    // so cancelling during startup also stops it. Isolate its lock and logs.
    let child = command
        .current_dir(root)
        .env("TMP", root)
        .env("TEMP", root)
        .env("TMPDIR", root)
        .arg("--hmcl2")
        .arg(root.join("port.json"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let mut service = Service {
        child,
        directory,
        #[cfg(windows)]
        job: None,
    };
    #[cfg(windows)]
    {
        service.job = Some(worker_job(&service.child)?);
    }
    Ok(service)
}

#[derive(Deserialize)]
struct PortFile {
    port: u16,
}

impl Service {
    async fn base_url(&mut self) -> Result<String, String> {
        let file = self.directory.path().join("port.json");
        for _ in 0..100 {
            if self.child.try_wait().map_err(|_| SERVICE_ERROR)?.is_some() {
                return Err(SERVICE_ERROR.into());
            }
            if let Ok(bytes) = fs::read(&file)
                && let Ok(info) = serde_json::from_slice::<PortFile>(&bytes)
            {
                if info.port < 1024 {
                    return Err(SERVICE_ERROR.into());
                }
                return Ok(format!("http://127.0.0.1:{}", info.port));
            }
            sleep(Duration::from_millis(100)).await;
        }
        Err("陶瓦组件启动超时，请重试".into())
    }
}

#[derive(Deserialize)]
struct Profile {
    name: String,
    kind: String,
}

#[derive(Deserialize)]
struct State {
    state: String,
    room: Option<String>,
    url: Option<String>,
    #[serde(default)]
    profiles: Vec<Profile>,
    #[serde(rename = "type")]
    failure: Option<u8>,
}

fn local_game_address(url: &str) -> Result<String, String> {
    let (host, port) = launcher_core::parse_server_address(url).map_err(|_| SERVICE_ERROR)?;
    if host != "127.0.0.1" || port < 1024 {
        return Err(SERVICE_ERROR.into());
    }
    Ok(format!("127.0.0.1:{port}"))
}

fn apply_state(state: State, updates: &Updates, host: bool) -> Result<(), String> {
    match state.state.as_str() {
        "host-scanning" if host => progress(updates, "请在单人世界中选择「对局域网开放」"),
        "host-starting" if host => progress(updates, "正在创建陶瓦房间…"),
        "guest-starting" | "guest-connecting" if !host => progress(updates, "正在连接房主…"),
        "host-ok" | "guest-ok" if host == (state.state == "host-ok") => {
            let (invite, address) = if host {
                let code = state
                    .room
                    .filter(|room| is_invite(room))
                    .ok_or(SERVICE_ERROR)?;
                (Some(code), None)
            } else {
                (
                    None,
                    Some(local_game_address(
                        state.url.as_deref().ok_or(SERVICE_ERROR)?,
                    )?),
                )
            };
            updates.send_modify(|view| {
                view.phase = "ready";
                view.message.clear();
                view.invite = invite;
                view.address = address;
                view.host_name = state
                    .profiles
                    .iter()
                    .find(|p| p.kind == "HOST")
                    .map(|p| p.name.clone());
                view.members = state.profiles.into_iter().map(|p| p.name).collect();
            });
        }
        "exception" => {
            return Err(match state.failure {
                Some(0) => "未能连接房主，请确认房间仍开放，或换用 Moss 邀请",
                Some(1) => "与房主的连接已中断",
                Some(2 | 3) => "陶瓦网络组件已退出，请重新联机",
                Some(4) => "房主已关闭世界",
                _ => "陶瓦联机协议异常，请检查双方版本",
            }
            .into());
        }
        _ => return Err("陶瓦房间已关闭，请重新联机".into()),
    }
    Ok(())
}

async fn prepare(updates: &Updates, cache: PathBuf) -> Result<Service, String> {
    let data = package(&cache, updates)
        .await
        .map_err(|_| COMPONENT_ERROR)?;
    progress(updates, "正在启动陶瓦联机…");
    let executable = tokio::task::spawn_blocking(move || unpack(data, &cache))
        .await
        .map_err(|_| SERVICE_ERROR)?
        .map_err(|_| SERVICE_ERROR)?;
    start_worker(executable).map_err(|_| SERVICE_ERROR.into())
}

pub(super) async fn run(
    updates: &Updates,
    player: &str,
    invite: Option<&str>,
    cache: PathBuf,
    worker: &tokio::sync::Mutex<Option<Service>>,
    mut stopped: tokio::sync::oneshot::Receiver<()>,
) -> Result<(), String> {
    if !cfg!(all(windows, target_arch = "x86_64")) {
        return Err("当前陶瓦组件仅支持 Windows x64".into());
    }
    let resolved;
    let invite = if let Some(code) = invite.filter(|s| s.starts_with(super::native::TERRA_PREFIX)) {
        resolved = tokio::select! {
            result = super::native::resolve_terracotta(updates, code, player) => result?,
            _ = &mut stopped => return Ok(()),
        };
        Some(resolved.as_str())
    } else {
        invite
    };
    let mut idle = worker.lock().await;
    let mut previous = idle.take();
    let mut service = match previous.take_if(|s| matches!(s.child.try_wait(), Ok(None))) {
        Some(service) => service,
        _ => tokio::select! {
            result = prepare(updates, cache) => result?,
            _ = &mut stopped => return Ok(()),
        },
    };
    let base = tokio::select! {
        result = service.base_url() => result?,
        _ = &mut stopped => return Ok(()),
    };
    let client = Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(3))
        .build()
        .map_err(|_| SERVICE_ERROR)?;
    let result = tokio::select! {
        result = async {
            let session = room(&mut service, &client, &base, updates, player, invite);
            tokio::pin!(session);
            tokio::select! {
                _ = super::native::share_terracotta(updates, player), if invite.is_none() => session.await,
                result = &mut session => result,
            }
        } => result,
        result = watch_guest(updates, Duration::from_secs(4), super::lan::world_exists), if invite.is_some() => result,
        _ = stopped => Ok(()),
    };
    // The official helper unpacks EasyTier under a new, timestamped path
    // on each worker start. Reset the room and stop EasyTier between sessions.
    // Never retain the process if shutdown could not be confirmed.
    let was_ready = updates.borrow().phase == "ready";
    if was_ready
        && matches!(service.child.try_wait(), Ok(None))
        && let Ok(response) = client.get(format!("{base}/state/ide")).send().await
        && response.status().is_success()
        && matches!(read_state(&client, &base).await, Ok(state) if state.state == "waiting")
    {
        *idle = Some(service);
    }
    result
}

async fn read_state(client: &Client, base: &str) -> Result<State, String> {
    let response = client
        .get(format!("{base}/state"))
        .send()
        .await
        .map_err(|_| SERVICE_ERROR)?;
    let data = bounded_body(response, 64 * 1024)
        .await
        .map_err(|_| SERVICE_ERROR)?;
    serde_json::from_slice(&data).map_err(|_| SERVICE_ERROR.into())
}

// EasyTier can keep the local listener open after a remote host disappears.
// Check the Minecraft response through the tunnel, not just the listener.
async fn watch_guest(
    updates: &Updates,
    delay: Duration,
    probe: impl AsyncFn(u16) -> bool,
) -> Result<(), String> {
    let mut missed = 0;
    loop {
        sleep(delay).await;
        let address = updates.borrow().address.clone();
        let Some(address) = address else { continue };
        let (_, port) = launcher_core::parse_server_address(&address).map_err(|_| SERVICE_ERROR)?;
        if probe(port).await {
            missed = 0;
        } else {
            missed += 1;
            if missed >= 3 {
                return Err("房主的世界已关闭或连续三次未响应，请重新加入".into());
            }
        }
    }
}

async fn room(
    service: &mut Service,
    client: &Client,
    base: &str,
    updates: &Updates,
    player: &str,
    invite: Option<&str>,
) -> Result<(), String> {
    let start = if let Some(room) = invite {
        client
            .get(format!("{base}/state/guesting"))
            .query(&[("room", room)])
    } else {
        client.get(format!("{base}/state/scanning"))
    };
    let response = start
        .query(&[("player", player)])
        .send()
        .await
        .map_err(|_| SERVICE_ERROR)?;
    if !response.status().is_success() {
        return Err("陶瓦未能建立房间，请核对邀请码后重试".into());
    }
    let started = Instant::now();
    loop {
        if service
            .child
            .try_wait()
            .map_err(|_| SERVICE_ERROR)?
            .is_some()
        {
            return Err(SERVICE_ERROR.into());
        }
        let state = read_state(client, base).await?;
        apply_state(state, updates, invite.is_none())?;
        if updates.borrow().phase == "connecting" && started.elapsed() > Duration::from_secs(90) {
            return Err("陶瓦联机超时，请检查世界是否已开放，然后重试".into());
        }
        sleep(Duration::from_millis(800)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::friends::{Engine, RoomView};

    #[tokio::test]
    async fn guest_waits_for_profiles_and_requires_consecutive_missed_replies() {
        let (updates, _) =
            tokio::sync::watch::channel(RoomView::connecting(Engine::Terracotta, false));
        let mut state = serde_json::json!({
            "state": "guest-ok", "url": "127.0.0.1:45678",
            "profiles": [{"kind": "LOCAL", "name": "Guest"}]
        });
        apply_state(
            serde_json::from_value(state.clone()).unwrap(),
            &updates,
            false,
        )
        .unwrap();
        assert!(updates.borrow().host_name.is_none());
        state["profiles"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"kind": "HOST", "name": "Host"}));
        apply_state(serde_json::from_value(state).unwrap(), &updates, false).unwrap();
        assert_eq!(updates.borrow().host_name.as_deref(), Some("Host"));
        let calls = std::cell::Cell::new(0);
        let result = watch_guest(&updates, Duration::ZERO, async |port| {
            assert_eq!(port, 45678);
            calls.set(calls.get() + 1);
            assert!(calls.get() <= 6);
            calls.get() == 3
        })
        .await;
        assert!(result.is_err());
        assert_eq!(calls.get(), 6);
    }

    #[test]
    fn worker_path_is_stable_and_changed_files_are_repaired() {
        let cache = tempfile::tempdir().unwrap();
        let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut tar = tar::Builder::new(encoder);
        for path in [EXE, DLL] {
            let mut header = tar::Header::new_gnu();
            header.set_size(4);
            header.set_mode(0o644);
            tar.append_data(&mut header, path, &b"test"[..]).unwrap();
        }
        let archive = tar.into_inner().unwrap().finish().unwrap();
        let path = unpack(archive.clone(), cache.path()).unwrap();
        fs::write(&path, b"edit").unwrap();
        assert_eq!(unpack(archive, cache.path()).unwrap(), path);
        assert_eq!(fs::read(path).unwrap(), b"test");
    }

    #[test]
    fn validates_invite_and_local_game_address() {
        assert!(is_invite("U/0000-0000-0000-0000"));
        assert!(!is_invite("U/1000-0000-0000-0000"));
        assert!(!is_invite("MOSS-1-invalid"));
        assert_eq!(local_game_address("127.0.0.1").unwrap(), "127.0.0.1:25565");
        assert!(local_game_address("192.168.0.1:8123").is_err());
        assert!(local_game_address("127.0.0.1:22").is_err());
    }
}
