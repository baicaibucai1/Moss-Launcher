use serde::{Deserialize, Serialize};
use std::{collections::HashMap, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    process::{Child, Command},
    time::{sleep, timeout},
};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Target {
    pub host: String,
    pub user: String,
    pub port: u16,
    pub identity: String,
    pub game: String,
    pub update: String,
    #[serde(default = "default_rcon_port")]
    pub rcon_port: u16,
}
fn default_rcon_port() -> u16 {
    25575
}
impl Target {
    pub fn rcon_port(&self) -> u16 {
        if self.rcon_port == 0 {
            25575
        } else {
            self.rcon_port
        }
    }
    pub fn validate(&self) -> Result<(), String> {
        if self.host.is_empty()
            || self.host.len() > 253
            || !self
                .host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-:".contains(&b))
        {
            return Err("主机名格式无效。".into());
        }
        if self.user.is_empty()
            || !self
                .user
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        {
            return Err("用户名格式无效。".into());
        }
        if self.port == 0 {
            return Err("SSH 端口无效。".into());
        }
        if !self.identity.is_empty()
            && (self.identity.ends_with(".pub")
                || !self
                    .identity
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b)))
        {
            return Err("私钥文件名无效。".into());
        }
        for service in [&self.game, &self.update] {
            if !service.ends_with(".service")
                || !service
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.@-".contains(&b))
            {
                return Err("systemd 服务名无效。".into());
            }
        }
        if self.game == self.update {
            return Err("Minecraft 与 Moss Server 必须使用不同服务名。".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Unit {
    pub state: String,
    pub detail: String,
    pub pid: Option<u32>,
    pub memory_bytes: Option<u64>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Sample {
    pub cpu: Option<f64>,
    pub kernel: String,
    pub uptime: u64,
    pub memory_kib: u64,
    pub available_kib: u64,
    pub disk_kib: u64,
    pub used_kib: u64,
    pub free_kib: u64,
    pub dependent: Option<bool>,
    pub game: Unit,
    pub update: Unit,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConsoleOutput {
    pub lines: Vec<String>,
    pub truncated: bool,
}

fn ssh_base_command(target: &Target) -> Result<Command, String> {
    target.validate()?;
    let ssh = if cfg!(windows) {
        let system = std::path::Path::new(r"C:\Windows\System32\OpenSSH\ssh.exe");
        if system.is_file() {
            system.to_path_buf()
        } else {
            return Err("找不到 Windows OpenSSH（C:\\Windows\\System32\\OpenSSH\\ssh.exe）。请安装 OpenSSH Client。".into());
        }
    } else {
        std::path::PathBuf::from("ssh")
    };
    let mut command = Command::new(ssh);
    command
        .args([
            "-T",
            "-oBatchMode=yes",
            "-oStrictHostKeyChecking=yes",
            "-oConnectTimeout=7",
            "-oConnectionAttempts=1",
            "-p",
        ])
        .arg(target.port.to_string());
    if !target.identity.is_empty() {
        let key = dirs::home_dir()
            .ok_or("无法读取用户主目录。".to_string())?
            .join(".ssh")
            .join(&target.identity);
        command.args(["-oIdentitiesOnly=yes", "-i"]).arg(key);
    }
    Ok(command)
}
fn rcon_ssh_command(target: &Target, local: u16) -> Result<Command, String> {
    target.validate()?;
    let mut command = ssh_base_command(target)?;
    command
        .args(["-N", "-oExitOnForwardFailure=yes", "-L"])
        .arg(format!(
            "127.0.0.1:{local}:127.0.0.1:{}",
            target.rcon_port()
        ))
        .arg(format!("{}@{}", target.user, target.host));
    Ok(command)
}
async fn ssh_script(target: &Target, script: &str, args: &[&str]) -> Result<Vec<u8>, String> {
    let mut command = ssh_base_command(target)?;
    command.arg(format!("{}@{}", target.user, target.host));
    command
        .args(["sh", "-s"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .map_err(|error| format!("无法启动 Windows OpenSSH 客户端：{error}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(script.as_bytes())
            .await
            .map_err(|_| "无法写入 SSH 请求。".to_string())?;
    }
    let output = timeout(Duration::from_secs(18), child.wait_with_output())
        .await
        .map_err(|_| "SSH 请求超时。".to_string())?
        .map_err(|_| "SSH 请求失败。".to_string())?;
    if !output.status.success() {
        return Err(failure(&output.stderr));
    }
    limited(&output.stdout).await
}
pub async fn limited(bytes: &[u8]) -> Result<Vec<u8>, String> {
    if bytes.len() > 32768 {
        Err("远端响应超过允许大小。".into())
    } else {
        Ok(bytes.to_vec())
    }
}
pub fn closed_early(bytes: &[u8]) -> bool {
    let text = String::from_utf8_lossy(bytes).to_ascii_lowercase();
    !text.contains("permission denied")
        && !text.contains("host key verification failed")
        && !text.contains("remote host identification has changed")
        && (text.contains("connection closed")
            || text.contains("connection reset")
            || text.contains("timed out"))
}
pub fn failure(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes).to_ascii_lowercase();
    if text.contains("host key verification failed")
        || text.contains("remote host identification has changed")
    {
        "SSH 主机指纹验证失败，请先通过可信渠道核对主机指纹。".into()
    } else if text.contains("permission denied") {
        "SSH 公钥认证失败，请检查账户和密钥配置。".into()
    } else if closed_early(bytes) {
        "SSH 握手意外中断，请检查网络后重试。".into()
    } else {
        "SSH 连接失败，请检查主机、端口和网络。".into()
    }
}

fn pair(value: &str) -> Option<(u64, u64)> {
    let mut parts = value.split_whitespace();
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}
fn unit(values: &HashMap<String, String>, prefix: &str) -> Unit {
    let load = values
        .get(&format!("{prefix}_LoadState"))
        .map(String::as_str)
        .unwrap_or("unknown");
    let active = values
        .get(&format!("{prefix}_ActiveState"))
        .map(String::as_str)
        .unwrap_or("unknown");
    Unit {
        state: if load == "not-found" {
            "missing"
        } else {
            active
        }
        .into(),
        detail: values
            .get(&format!("{prefix}_SubState"))
            .cloned()
            .unwrap_or_else(|| active.into()),
        pid: values
            .get(&format!("{prefix}_MainPID"))
            .and_then(|v| v.parse().ok())
            .filter(|v| *v > 0),
        memory_bytes: values
            .get(&format!("{prefix}_MemoryCurrent"))
            .and_then(|v| v.parse().ok())
            .filter(|v| *v > 0),
    }
}
pub fn parse(raw: &str, update_name: &str) -> Result<Sample, String> {
    let mut values = HashMap::new();
    for line in raw.lines().filter(|line| line.len() <= 4096) {
        if let Some((key, value)) = line.split_once('=')
            && values.insert(key.to_owned(), value.to_owned()).is_some()
        {
            return Err("远端响应包含重复字段。".into());
        }
    }
    if values.get("complete").map(String::as_str) != Some("1") {
        return Err("远端采样数据不完整。".into());
    }
    let number = |key: &str| {
        values
            .get(key)
            .and_then(|value| value.parse::<u64>().ok())
            .ok_or_else(|| "远端采样数据格式无效。".to_string())
    };
    let memory = number("memory")?;
    let available = number("available")?;
    let disk = number("disk")?;
    let used = number("used")?;
    let free = number("free")?;
    let uptime = number("uptime")?;
    if available > memory
        || used > disk
        || free > disk
        || used.saturating_add(free) > disk.saturating_add(1)
    {
        return Err("远端资源计数不一致。".into());
    }
    let cpu = match (
        values.get("start").and_then(|s| pair(s)),
        values.get("end").and_then(|s| pair(s)),
    ) {
        (Some((start, idle_start)), Some((end, idle_end)))
            if end > start && idle_end >= idle_start && idle_end - idle_start <= end - start =>
        {
            let total = end - start;
            let idle = idle_end - idle_start;
            Some((total.saturating_sub(idle) as f64 * 100.0 / total as f64).clamp(0.0, 100.0))
        }
        _ => None,
    };
    let dependent = values
        .get("game_Requires")
        .map(|required| required.split_whitespace().any(|name| name == update_name));
    Ok(Sample {
        cpu,
        kernel: values.get("kernel").cloned().unwrap_or_default(),
        uptime,
        memory_kib: memory,
        available_kib: available,
        disk_kib: disk,
        used_kib: used,
        free_kib: free,
        dependent,
        game: unit(&values, "game"),
        update: unit(&values, "update"),
    })
}

pub async fn sample(target: &Target) -> Result<Sample, String> {
    const SCRIPT: &str = "set -eu\nawk '/^cpu / {t=0; for(i=2;i<=NF;i++) t+=$i; printf \"start=%d %d\\n\", t, $5+$6}' /proc/stat\nsleep 1\nawk '/^cpu / {t=0; for(i=2;i<=NF;i++) t+=$i; printf \"end=%d %d\\n\", t, $5+$6}' /proc/stat\nawk '/^MemTotal:/ {m=$2} /^MemAvailable:/ {a=$2} END {print \"memory=\" m; print \"available=\" a}' /proc/meminfo\nawk '{printf \"uptime=%d\\n\",$1}' /proc/uptime\ndf -Pk / | awk 'NR==2 {print \"disk=\" $2; print \"used=\" $3; print \"free=\" $4}'\nuname -sr | sed 's/^/kernel=/'\nsystemctl show \"$1\" -p LoadState -p ActiveState -p SubState -p MainPID -p MemoryCurrent -p Requires | sed 's/^/game_/'\nsystemctl show \"$2\" -p LoadState -p ActiveState -p SubState -p MainPID -p MemoryCurrent -p Requires | sed 's/^/update_/'\nprintf 'complete=1\\n'";
    let mut last = String::new();
    for attempt in 0..2 {
        match ssh_script(target, SCRIPT, &[&target.game, &target.update]).await {
            Ok(bytes) => {
                return parse(
                    &String::from_utf8(bytes).map_err(|_| "采样响应不是有效 UTF-8。")?,
                    &target.update,
                );
            }
            Err(error) => {
                last = error;
                if attempt == 0 && !last.contains("握手意外中断") {
                    break;
                }
            }
        }
    }
    Err(last)
}

#[cfg(test)]
mod ssh_command_tests {
    use super::*;

    #[test]
    fn configured_private_key_disables_agent_identity_fallback() {
        let target = Target {
            host: "mc.example.org".into(),
            user: "monitor".into(),
            port: 35382,
            identity: "example_key".into(),
            game: "game.service".into(),
            update: "update.service".into(),
            rcon_port: 25575,
        };
        let command = ssh_base_command(&target).unwrap();
        let arguments: Vec<_> = command
            .as_std()
            .get_args()
            .map(|value| value.to_string_lossy().into_owned())
            .collect();
        assert!(
            arguments
                .iter()
                .any(|value| value == "-oIdentitiesOnly=yes")
        );
        let key_option = arguments.iter().position(|value| value == "-i").unwrap();
        let key = std::path::Path::new(&arguments[key_option + 1]);
        assert_eq!(key.file_name().unwrap(), "example_key");
        assert_eq!(key.parent().unwrap().file_name().unwrap(), ".ssh");
    }

    #[test]
    fn rcon_forward_options_precede_the_ssh_destination() {
        let target = Target {
            host: "mc.example.org".into(),
            user: "monitor".into(),
            port: 35382,
            identity: String::new(),
            game: "game.service".into(),
            update: "update.service".into(),
            rcon_port: 25575,
        };
        let command = rcon_ssh_command(&target, 42000).unwrap();
        let arguments: Vec<_> = command
            .as_std()
            .get_args()
            .map(|value| value.to_string_lossy().into_owned())
            .collect();
        let destination = arguments
            .iter()
            .position(|value| value == "monitor@mc.example.org")
            .unwrap();
        let forward = arguments.iter().position(|value| value == "-L").unwrap();
        assert!(forward < destination);
        assert_eq!(arguments[forward + 1], "127.0.0.1:42000:127.0.0.1:25575");
        assert_eq!(
            arguments
                .iter()
                .filter(|value| *value == "monitor@mc.example.org")
                .count(),
            1
        );
    }
}

pub fn validate_operation(operation: &str) -> Result<(), String> {
    if ["start", "stop", "restart"].contains(&operation) {
        Ok(())
    } else {
        Err("不支持的服务操作。".into())
    }
}
pub fn action_target(target: &Target, service: &str) -> Result<(), String> {
    target.validate()?;
    if service == target.game || service == target.update {
        Ok(())
    } else {
        Err("服务不在当前服务器配置中。".into())
    }
}
pub async fn action(target: &Target, service: &str, operation: &str) -> Result<(), String> {
    action_target(target, service)?;
    validate_operation(operation)?;
    ssh_script(
        target,
        "set -eu\nexec systemctl \"$1\" \"$2\"\n",
        &[operation, service],
    )
    .await?;
    Ok(())
}
pub async fn console(target: &Target, service: &str) -> Result<ConsoleOutput, String> {
    action_target(target, service)?;
    let bytes = ssh_script(
        target,
        "set -eu\njournalctl --no-pager -n 180 -u \"$1\" -o short-iso\n",
        &[service],
    )
    .await?;
    let text = String::from_utf8_lossy(&bytes);
    let all: Vec<_> = text.lines().collect();
    Ok(ConsoleOutput {
        lines: all
            .iter()
            .rev()
            .take(180)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(|line| line.chars().take(1200).collect())
            .collect(),
        truncated: all.len() > 180,
    })
}

pub fn validate_rcon_input(port: u16, password: &str, command: &str) -> Result<(), String> {
    if port == 0
        || password.is_empty()
        || password.len() > 256
        || command.trim().is_empty()
        || command.len() > 1024
        || command.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r')
    {
        Err("RCON 端口、密码或命令无效。".into())
    } else {
        Ok(())
    }
}
async fn write_packet(
    stream: &mut TcpStream,
    id: i32,
    kind: i32,
    body: &[u8],
) -> Result<(), String> {
    let length = body
        .len()
        .checked_add(10)
        .filter(|length| *length <= 4096)
        .ok_or("RCON 封包过长。")?;
    stream
        .write_all(&(length as i32).to_le_bytes())
        .await
        .map_err(|_| "RCON 写入失败。".to_string())?;
    stream
        .write_all(&id.to_le_bytes())
        .await
        .map_err(|_| "RCON 写入失败。".to_string())?;
    stream
        .write_all(&kind.to_le_bytes())
        .await
        .map_err(|_| "RCON 写入失败。".to_string())?;
    stream
        .write_all(body)
        .await
        .map_err(|_| "RCON 写入失败。".to_string())?;
    stream
        .write_all(&[0, 0])
        .await
        .map_err(|_| "RCON 写入失败。".to_string())?;
    stream
        .flush()
        .await
        .map_err(|_| "RCON 写入失败。".to_string())
}
async fn read_packet(stream: &mut TcpStream) -> Result<(i32, i32, Vec<u8>), String> {
    let mut size = [0; 4];
    timeout(Duration::from_secs(4), stream.read_exact(&mut size))
        .await
        .map_err(|_| "RCON 读取超时。".to_string())?
        .map_err(|_| "RCON 响应缺失。".to_string())?;
    let length = i32::from_le_bytes(size);
    if !(10..=4096).contains(&length) {
        return Err("RCON 响应长度无效。".into());
    }
    let mut packet = vec![0; length as usize];
    timeout(Duration::from_secs(4), stream.read_exact(&mut packet))
        .await
        .map_err(|_| "RCON 读取超时。".to_string())?
        .map_err(|_| "RCON 响应不完整。".to_string())?;
    if packet[packet.len() - 2..] != [0, 0] {
        return Err("RCON 响应终止符无效。".into());
    }
    Ok((
        i32::from_le_bytes(packet[0..4].try_into().unwrap()),
        i32::from_le_bytes(packet[4..8].try_into().unwrap()),
        packet[8..packet.len() - 2].to_vec(),
    ))
}
struct Tunnel(Child);
impl Drop for Tunnel {
    fn drop(&mut self) {
        let _ = self.0.start_kill();
    }
}
async fn rcon_tunnel(target: &Target) -> Result<(Tunnel, u16), String> {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|_| "无法分配本机 RCON 隧道端口。".to_string())?;
    let local = listener
        .local_addr()
        .map_err(|_| "无法读取本机 RCON 隧道端口。".to_string())?
        .port();
    drop(listener);
    let mut command = rcon_ssh_command(target, local)?;
    command
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let child = command
        .spawn()
        .map_err(|_| "无法启动 SSH RCON 隧道。".to_string())?;
    Ok((Tunnel(child), local))
}

pub async fn send_rcon(target: &Target, password: &str, command: &str) -> Result<String, String> {
    target.validate()?;
    validate_rcon_input(target.rcon_port(), password, command)?;
    let (mut _tunnel, port) = rcon_tunnel(target).await?;
    let mut stream = None;
    for _ in 0..40 {
        if _tunnel
            .0
            .try_wait()
            .map_err(|_| "检查 SSH 隧道失败。".to_string())?
            .is_some()
        {
            return Err("SSH RCON 隧道未能建立，请检查连接和转发权限。".into());
        }
        if let Ok(connected) = TcpStream::connect(("127.0.0.1", port)).await {
            stream = Some(connected);
            break;
        }
        sleep(Duration::from_millis(100)).await;
    }
    let mut stream = stream.ok_or("SSH RCON 隧道连接超时。".to_string())?;
    write_packet(&mut stream, 1, 3, password.as_bytes()).await?;
    let (id, kind, _) = read_packet(&mut stream).await?;
    if id == -1 || kind != 2 {
        return Err("RCON 密码错误或认证失败。".into());
    }
    write_packet(&mut stream, 2, 2, command.as_bytes()).await?;
    let (id, kind, response) = read_packet(&mut stream).await?;
    if id != 2 || kind != 0 {
        return Err("Minecraft 返回了无效的 RCON 响应。".into());
    }
    Ok(String::from_utf8_lossy(&response)
        .chars()
        .take(4096)
        .collect())
}

#[cfg(test)]
mod tests;
