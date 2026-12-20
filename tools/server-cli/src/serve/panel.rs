use super::{HttpRequest, is_authorized, read_request, reason, send_response_extra};
use crate::admin::{Action, Project};
use anyhow::{Context, Result, ensure};
use serde_json::json;
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::{sync::Arc, time::Duration};

fn header<'a>(req: &'a HttpRequest, key: &str) -> Option<&'a str> {
    let mut values = req
        .header
        .lines()
        .skip(1)
        .filter_map(|line| line.split_once(':'))
        .filter(|(k, _)| k.trim().eq_ignore_ascii_case(key))
        .map(|(_, v)| v.trim());
    let value = values.next()?;
    values.next().is_none().then_some(value)
}
fn allowed(req: &HttpRequest, host: &str, key: &str) -> bool {
    !key.is_empty()
        && req.method == "POST"
        && req.path == "/admin"
        && req.query.is_none()
        && header(req, "Host") == Some(host)
        && header(req, "Origin") == Some(format!("http://{host}").as_str())
        && header(req, "Content-Type") == Some("application/json")
        && header(req, "Authorization").is_some()
        && is_authorized(&req.header, Some(key))
}
fn serve(mut stream: TcpStream, project: &Project, host: &str, key: &str) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(8)))?;
    let Some(req) = read_request(&mut stream)? else {
        return Ok(());
    };
    let (status, mime, body) =
        if req.method == "GET" && header(&req, "Host") == Some(host) && req.query.is_none() {
            match req.path.as_str() {
                "/" => (
                    200,
                    "text/html",
                    include_str!("panel.html").as_bytes().to_vec(),
                ),
                "/panel.js" => (
                    200,
                    "text/javascript",
                    include_str!("panel.js").as_bytes().to_vec(),
                ),
                "/panel.css" => (
                    200,
                    "text/css",
                    include_str!("panel.css").as_bytes().to_vec(),
                ),
                _ => (404, "text/plain", vec![]),
            }
        } else if allowed(&req, host, key) {
            let action = serde_json::from_slice::<Action>(&req.body).context("管理请求无效");
            match action.and_then(|a| project.execute(a)) {
                Ok(data) => (200, "application/json", serde_json::to_vec(&data)?),
                Err(e) => (
                    400,
                    "application/json",
                    serde_json::to_vec(&json!({"error":format!("{e:#}")}))?,
                ),
            }
        } else {
            (
                403,
                "application/json",
                br#"{"error":"Access denied"}"#.to_vec(),
            )
        };
    send_response_extra(&mut stream,status,reason(status),&format!("{mime}; charset=utf-8"),&body,"no-store",&[
        ("Content-Security-Policy".into(),"default-src 'none'; connect-src 'self'; script-src 'self'; style-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'".into()),
        ("Referrer-Policy".into(),"no-referrer".into())
    ],true)
}
pub fn run(project: Project, port: u16) -> Result<()> {
    let key = std::env::var("MOSSBRIDGE_ADMIN_KEY").context("请单独设置 MOSSBRIDGE_ADMIN_KEY")?;
    ensure!(
        key.len() >= 24
            && key.len() <= 256
            && key.bytes().all(|b| b.is_ascii_graphic())
            && std::env::var("MOSSBRIDGE_ACCESS_KEY").ok().as_ref() != Some(&key),
        "管理密钥需要 24 至 256 个可见 ASCII 字符，且不可与玩家密钥相同"
    );
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))?;
    let host = listener.local_addr()?.to_string();
    println!("Moss 本机管理面板 http://{host}/");
    let shared = Arc::new((project, host, key));
    for stream in listener.incoming() {
        let stream = stream?;
        // Browsers may preconnect without sending a request. Keep a bounded
        // number of independent connections so those cannot stall the UI.
        if Arc::strong_count(&shared) > 8 {
            continue;
        }
        let state = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("moss-panel".into())
            .spawn(move || {
                if let Err(e) = serve(stream, &state.0, &state.1, &state.2) {
                    eprintln!("管理请求失败 {e:#}");
                }
            })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn admin_requests_require_exact_loopback_origin_host_and_secret() {
        let host = "127.0.0.1:38481";
        let mut request = HttpRequest {
            method: "POST".into(),
            path: "/admin".into(),
            query: None,
            header: format!(
                "POST /admin HTTP/1.1\r\nHost: {host}\r\nOrigin: http://{host}\r\nContent-Type: application/json\r\nAuthorization: Bearer demo"
            ),
            body: vec![],
        };
        assert!(allowed(&request, host, "demo"));
        assert!(!allowed(&request, host, "different"));
        assert!(!allowed(&request, host, ""));
        request.header.push_str("\r\nHost: localhost");
        assert!(!allowed(&request, host, "demo"));
        request.header = format!(
            "POST /admin HTTP/1.1\r\nHost: {host}\r\nOrigin: http://other\r\nContent-Type: application/json\r\nAuthorization: Bearer demo"
        );
        assert!(!allowed(&request, host, "demo"));
    }
}
