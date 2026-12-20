//! Minecraft Java status probe shared by the launcher and local operator tools.
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{Cursor, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

const PROTOCOL_VERSION: i32 = 767;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(4);
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_STATUS_PACKET_BYTES: i32 = 4 * 1024 * 1024;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerStatus {
    pub host: String,
    pub port: u16,
    pub motd: String,
    pub online_players: u32,
    pub max_players: u32,
    pub player_names: Vec<String>,
    pub version_name: Option<String>,
    pub protocol: Option<i32>,
    pub latency_ms: u64,
    pub favicon: Option<String>,
}

#[derive(Debug, Deserialize)]
struct StatusResponse {
    #[serde(default)]
    description: Value,
    #[serde(default)]
    players: Option<Players>,
    #[serde(default)]
    version: Option<Version>,
    #[serde(default)]
    favicon: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Players {
    #[serde(default)]
    max: u32,
    #[serde(default)]
    online: u32,
    #[serde(default)]
    sample: Vec<PlayerSample>,
}

#[derive(Debug, Deserialize)]
struct PlayerSample {
    #[serde(default)]
    name: String,
}

#[derive(Debug, Deserialize)]
struct Version {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    protocol: Option<i32>,
}

pub fn ping_server(address: &str) -> Result<ServerStatus> {
    let (host, port) = parse_server_address(address)?;
    let started = Instant::now();
    let mut stream = connect_server(&host, port)?;
    stream.set_nodelay(true).context("无法配置服务器连接")?;

    let mut handshake = Vec::new();
    write_varint(&mut handshake, PROTOCOL_VERSION);
    write_string(&mut handshake, &host);
    handshake.extend_from_slice(&port.to_be_bytes());
    write_varint(&mut handshake, 1);

    stream
        .write_all(&frame_packet(0, &handshake))
        .context("无法发送服务器握手")?;
    stream
        .write_all(&frame_packet(0, &[]))
        .context("无法请求服务器状态")?;

    let packet_length = read_varint(&mut stream).context("服务器没有返回状态数据")?;
    if !(1..=MAX_STATUS_PACKET_BYTES).contains(&packet_length) {
        bail!("服务器状态数据长度异常：{packet_length}");
    }

    let mut packet = vec![0_u8; packet_length as usize];
    stream
        .read_exact(&mut packet)
        .context("服务器状态数据不完整")?;
    let mut packet = Cursor::new(packet);
    let packet_id = read_varint(&mut packet).context("服务器状态包缺少编号")?;
    if packet_id != 0 {
        bail!("服务器返回了未知状态包：{packet_id}");
    }

    let json_length = read_varint(&mut packet).context("服务器状态响应缺少 JSON 长度")?;
    if !(0..=MAX_STATUS_PACKET_BYTES).contains(&json_length) {
        bail!("服务器状态 JSON 长度异常：{json_length}");
    }
    let mut json = vec![0_u8; json_length as usize];
    packet
        .read_exact(&mut json)
        .context("服务器状态 JSON 不完整")?;
    let response: StatusResponse =
        serde_json::from_slice(&json).context("服务器状态 JSON 无法解析")?;

    let players = response.players.unwrap_or(Players {
        max: 0,
        online: 0,
        sample: Vec::new(),
    });
    let version = response.version.unwrap_or(Version {
        name: None,
        protocol: None,
    });
    let player_names = players
        .sample
        .into_iter()
        .map(|player| player.name.trim().to_string())
        .filter(|name| !name.is_empty())
        .take(64)
        .collect();
    let favicon = response
        .favicon
        .filter(|favicon| favicon.starts_with("data:image/"));

    Ok(ServerStatus {
        host,
        port,
        motd: flatten_component(&response.description),
        online_players: players.online,
        max_players: players.max,
        player_names,
        version_name: version.name,
        protocol: version.protocol,
        latency_ms: started.elapsed().as_millis() as u64,
        favicon,
    })
}

fn connect_server(host: &str, port: u16) -> Result<TcpStream> {
    let addresses = (host, port)
        .to_socket_addrs()
        .with_context(|| format!("无法解析服务器地址 {host}:{port}"))?;
    let mut last_error = None;
    let mut attempted = 0_u8;

    for address in addresses.take(4) {
        attempted += 1;
        match TcpStream::connect_timeout(&address, CONNECT_TIMEOUT) {
            Ok(stream) => {
                stream
                    .set_read_timeout(Some(IO_TIMEOUT))
                    .context("无法设置服务器读取超时")?;
                stream
                    .set_write_timeout(Some(IO_TIMEOUT))
                    .context("无法设置服务器写入超时")?;
                return Ok(stream);
            }
            Err(error) => last_error = Some(error),
        }
    }

    match last_error {
        Some(error) if attempted > 0 => {
            Err(error).with_context(|| format!("无法连接服务器 {host}:{port}"))
        }
        _ => bail!("服务器地址 {host}:{port} 没有可用的网络地址"),
    }
}

fn frame_packet(packet_id: i32, body: &[u8]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(body.len() + 5);
    write_varint(&mut payload, packet_id);
    payload.extend_from_slice(body);

    let mut packet = Vec::with_capacity(payload.len() + 5);
    write_varint(&mut packet, payload.len() as i32);
    packet.extend_from_slice(&payload);
    packet
}

fn write_string(output: &mut Vec<u8>, value: &str) {
    let bytes = value.as_bytes();
    write_varint(output, bytes.len() as i32);
    output.extend_from_slice(bytes);
}

fn write_varint(output: &mut Vec<u8>, mut value: i32) {
    loop {
        let mut byte = (value as u8) & 0x7f;
        value = ((value as u32) >> 7) as i32;
        if value != 0 {
            byte |= 0x80;
        }
        output.push(byte);
        if value == 0 {
            break;
        }
    }
}

fn read_varint(reader: &mut impl Read) -> Result<i32> {
    let mut value = 0_u32;
    for position in 0..5 {
        let mut byte = [0_u8; 1];
        reader.read_exact(&mut byte).context("读取 VarInt 失败")?;
        value |= u32::from(byte[0] & 0x7f) << (position * 7);
        if byte[0] & 0x80 == 0 {
            return Ok(value as i32);
        }
    }

    bail!("服务器返回的 VarInt 过长")
}

pub fn parse_server_address(input: &str) -> Result<(String, u16)> {
    let input = input.trim();
    if input.is_empty() {
        bail!("服务器地址为空");
    }

    if let Some(rest) = input.strip_prefix('[') {
        let Some((host, remainder)) = rest.split_once(']') else {
            bail!("IPv6 服务器地址缺少右方括号");
        };
        let host = host.trim();
        validate_server_host(host)?;
        let port = match remainder.strip_prefix(':') {
            Some(port) if !port.is_empty() => parse_port(port)?,
            Some(_) | None => 25565,
        };
        return Ok((host.to_string(), port));
    }

    if let Some((host, port)) = input.rsplit_once(':')
        && !host.contains(':')
    {
        let host = host.trim();
        validate_server_host(host)?;
        return Ok((host.to_string(), parse_port(port)?));
    }

    if input.contains(':') {
        validate_server_host(input)?;
        return Ok((input.to_string(), 25565));
    }

    validate_server_host(input)?;
    Ok((input.to_string(), 25565))
}

fn validate_server_host(host: &str) -> Result<()> {
    if host.is_empty() {
        bail!("服务器主机名为空");
    }
    if host.chars().any(|character| {
        character.is_control()
            || character.is_whitespace()
            || matches!(character, '/' | '\\' | '?' | '#' | '@' | '[' | ']')
    }) {
        bail!("服务器主机名包含不可用字符：{host}");
    }
    Ok(())
}

fn parse_port(value: &str) -> Result<u16> {
    let port = value
        .trim()
        .parse::<u16>()
        .with_context(|| format!("服务器端口无效：{value}"))?;
    if port == 0 {
        bail!("服务器端口不能为 0");
    }
    Ok(port)
}

fn flatten_component(value: &Value) -> String {
    let mut output = String::new();
    append_component(value, &mut output);
    output.trim().to_string()
}

fn append_component(value: &Value, output: &mut String) {
    match value {
        Value::String(text) => append_plain_text(text, output),
        Value::Array(parts) => {
            for part in parts {
                append_component(part, output);
            }
        }
        Value::Object(component) => {
            if let Some(text) = component.get("text").and_then(Value::as_str) {
                append_plain_text(text, output);
            } else if let Some(text) = component.get("translate").and_then(Value::as_str) {
                append_plain_text(text, output);
            }
            if let Some(extra) = component.get("extra") {
                append_component(extra, output);
            }
        }
        _ => {}
    }
}

fn append_plain_text(text: &str, output: &mut String) {
    let mut characters = text.chars();
    while let Some(character) = characters.next() {
        if character == '§' {
            characters.next();
        } else {
            output.push(character);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{flatten_component, parse_server_address, read_varint, write_varint};
    use serde_json::json;
    use std::io::Cursor;

    #[test]
    fn parses_host_port_forms() {
        assert_eq!(
            parse_server_address("play.example.com:25565").expect("host and port"),
            ("play.example.com".to_string(), 25565)
        );
        assert_eq!(
            parse_server_address("play.example.com").expect("default port"),
            ("play.example.com".to_string(), 25565)
        );
        assert_eq!(
            parse_server_address("[::1]:25566").expect("bracketed IPv6"),
            ("::1".to_string(), 25566)
        );
        assert!(parse_server_address("example.com:0").is_err());
        assert!(parse_server_address("example.com/path:25565").is_err());
        assert!(parse_server_address("bad host:25565").is_err());
        assert!(parse_server_address("user@example.com:25565").is_err());
    }

    #[test]
    fn varint_round_trips_negative_and_positive_values() {
        for value in [-1, 0, 127, 128, 767, i32::MAX] {
            let mut bytes = Vec::new();
            write_varint(&mut bytes, value);
            let mut cursor = Cursor::new(bytes);
            assert_eq!(read_varint(&mut cursor).expect("read VarInt"), value);
        }
    }

    #[test]
    fn flattens_and_cleans_text_components() {
        let component = json!({
            "text": "§aMoss",
            "extra": [
                "bridge",
                { "text": " 服务器" }
            ]
        });
        assert_eq!(flatten_component(&component), "Mossbridge 服务器");
    }
}
