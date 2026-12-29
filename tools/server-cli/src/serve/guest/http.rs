//! Strict one-request HTTP/1.1 subset for the isolated loopback listener.
use super::{Error, Service, releases::Resource};
use crate::serve::{MAX_HEADER_BYTES, find_header_end, reason, send_response, send_response_extra};
use mossbridge_protocol::v2::{DISCOVERY_PATH, ErrorResponse};
use serde::Deserialize;
use std::{
    collections::HashMap,
    io::{Read, Write},
    net::TcpStream,
    time::{Duration, Instant},
};

const PRESENTATION: &str = "/v2/presentation";
const LOGIN: &str = "/v2/sessions";
const LOGOUT: &str = "/v2/sessions/current";
const MAX_BODY: usize = 1024;
const TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Login {
    method: String,
    player_name: String,
}

enum Request {
    Discover,
    Login(String),
    Logout(String),
    Presentation(String),
    Release(String, Resource),
}

fn read(stream: &mut TcpStream, buffer: &mut Vec<u8>, deadline: Instant) -> Result<(), Error> {
    let left = deadline
        .checked_duration_since(Instant::now())
        .ok_or(Error::Invalid)?;
    stream
        .set_read_timeout(Some(left))
        .map_err(|_| Error::Invalid)?;
    let mut chunk = [0; 2048];
    let n = stream.read(&mut chunk).map_err(|_| Error::Invalid)?;
    if n == 0 || Instant::now() >= deadline {
        return Err(Error::Invalid);
    }
    buffer.extend_from_slice(&chunk[..n]);
    Ok(())
}

fn parse(
    stream: &mut TcpStream,
    head: &mut bool,
    releases_enabled: bool,
) -> Result<Request, Error> {
    let deadline = Instant::now() + TIMEOUT;
    let local = stream.local_addr().map_err(|_| Error::Invalid)?;
    if !local.ip().is_loopback() || !stream.peer_addr().is_ok_and(|peer| peer.ip().is_loopback()) {
        return Err(Error::Denied);
    }
    let mut bytes = Vec::new();
    let end = loop {
        read(stream, &mut bytes, deadline)?;
        if let Some(end) = find_header_end(&bytes) {
            break end;
        }
        if bytes.len() > MAX_HEADER_BYTES + 3 {
            return Err(Error::TooLarge);
        }
    };
    if end > MAX_HEADER_BYTES {
        return Err(Error::TooLarge);
    }
    let header = std::str::from_utf8(&bytes[..end]).map_err(|_| Error::Invalid)?;
    let mut lines = header.split("\r\n");
    let mut parts = lines.next().ok_or(Error::Invalid)?.split(' ');
    let method = parts.next().ok_or(Error::Invalid)?;
    *head = method == "HEAD";
    let path = parts.next().ok_or(Error::Invalid)?;
    let resource = if releases_enabled {
        Resource::parse(path)?
    } else {
        None
    };
    if method.is_empty()
        || !method.bytes().all(|c| c.is_ascii_uppercase())
        || parts.next() != Some("HTTP/1.1")
        || parts.next().is_some()
        || !path.starts_with('/')
        || path.starts_with("//")
        || (resource.is_none() && !path.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'/'))
    {
        return Err(Error::Invalid);
    }
    let mut headers = HashMap::new();
    for line in lines {
        let (key, value) = line.split_once(':').ok_or(Error::Invalid)?;
        let key = key.to_ascii_lowercase();
        // No proxies, forwarded hosts, browser origins, cookies or ambiguous framing.
        if !matches!(
            key.as_str(),
            "host"
                | "content-type"
                | "content-length"
                | "authorization"
                | "accept"
                | "accept-encoding"
                | "user-agent"
                | "connection"
        ) || !value.bytes().all(|b| b == b' ' || b.is_ascii_graphic())
            || headers.insert(key, value.trim()).is_some()
        {
            return Err(Error::Invalid);
        }
    }
    if headers.get("host").copied() != Some(local.to_string().as_str()) {
        return Err(Error::Invalid);
    }
    let length = match headers.get("content-length") {
        Some(v) if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) => {
            v.parse::<usize>().map_err(|_| Error::TooLarge)?
        }
        Some(_) => return Err(Error::Invalid),
        None => 0,
    };
    if length > MAX_BODY {
        return Err(Error::TooLarge);
    }
    let start = end + 4;
    if bytes.len() > start + length
        || (path != LOGIN && length != 0)
        || (resource.is_none()
            && !matches!(path, LOGOUT | PRESENTATION)
            && headers.contains_key("authorization"))
        || ((path == PRESENTATION || resource.is_some()) && headers.contains_key("content-type"))
    {
        return Err(Error::Invalid);
    }
    match path {
        DISCOVERY_PATH if !matches!(method, "GET" | "HEAD") => Err(Error::Method("GET, HEAD")),
        DISCOVERY_PATH => Ok(Request::Discover),
        LOGOUT if method != "DELETE" => Err(Error::Method("DELETE")),
        _ if (path == PRESENTATION || resource.is_some()) && method != "GET" => {
            Err(Error::Method("GET"))
        }
        _ if matches!(path, LOGOUT | PRESENTATION) || resource.is_some() => {
            let (scheme, token) = headers
                .get("authorization")
                .and_then(|v| v.split_once(' '))
                .ok_or(Error::Unauthorized)?;
            if !scheme.eq_ignore_ascii_case("bearer") {
                return Err(Error::Unauthorized);
            }
            Ok(if let Some(target) = resource {
                Request::Release(token.into(), target)
            } else if path == LOGOUT {
                Request::Logout(token.into())
            } else {
                Request::Presentation(token.into())
            })
        }
        LOGIN if method != "POST" => Err(Error::Method("POST")),
        LOGIN => {
            let mut mime = headers
                .get("content-type")
                .ok_or(Error::Invalid)?
                .split(';')
                .map(str::trim);
            if !mime
                .next()
                .is_some_and(|s| s.eq_ignore_ascii_case("application/json"))
                || mime
                    .next()
                    .is_some_and(|p| !p.eq_ignore_ascii_case("charset=utf-8"))
                || mime.next().is_some()
                || length == 0
            {
                return Err(Error::Invalid);
            }
            while bytes.len() < start + length {
                read(stream, &mut bytes, deadline)?;
            }
            let body = &bytes[start..];
            if body.len() != length || body.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{')
            {
                return Err(Error::Invalid);
            }
            let login: Login = serde_json::from_slice(body).map_err(|_| Error::Invalid)?;
            if login.method != "guest" {
                return Err(Error::Invalid);
            }
            Ok(Request::Login(login.player_name))
        }
        _ => Err(Error::Missing),
    }
}

fn failure(stream: &mut TcpStream, error: Error, head: bool) -> anyhow::Result<()> {
    let mut extra = Vec::new();
    let (status, code) = match error {
        Error::Invalid => (400, "invalid_request"),
        Error::TooLarge => (413, "too_large"),
        Error::Unauthorized => {
            extra.push(("WWW-Authenticate".into(), "Bearer".into()));
            (401, "session_required")
        }
        Error::Denied => (403, "access_denied"),
        Error::Missing => (404, "not_found"),
        Error::Method(allow) => {
            extra.push(("Allow".into(), allow.into()));
            (405, "method_not_allowed")
        }
        Error::Conflict => (409, "name_conflict"),
        Error::Limited => (429, "rate_limited"),
        Error::Unavailable => (503, "unavailable"),
    };
    let message = if status == 503 {
        "Service Unavailable"
    } else {
        reason(status)
    };
    let body = serde_json::to_vec(&ErrorResponse::new(code, message))?;
    send_response_extra(
        stream,
        status,
        message,
        "application/json; charset=utf-8",
        &body,
        "no-store",
        &extra,
        !head,
    )
}

fn success(
    stream: &mut TcpStream,
    value: &impl serde::Serialize,
    head: bool,
) -> anyhow::Result<()> {
    let Ok(body) = serde_json::to_vec(value) else {
        return failure(stream, Error::Unavailable, head);
    };
    send_response(
        stream,
        200,
        reason(200),
        "application/json; charset=utf-8",
        &body,
        "no-store",
        !head,
    )
}

pub(super) fn handle(mut stream: TcpStream, service: &Service) -> anyhow::Result<()> {
    stream.set_write_timeout(Some(TIMEOUT))?;
    let mut head = false;
    // Consume a bounded request even on 429, so HEAD stays bodyless and the
    // peer can read the reply before close. Never dispatch a limited request.
    let result = service.rate().and(parse(
        &mut stream,
        &mut head,
        !service.policy.releases.is_empty(),
    ));
    match result {
        Ok(Request::Discover) => match service.ready() {
            Ok(()) => success(&mut stream, &service.descriptor, head),
            Err(e) => failure(&mut stream, e, head),
        },
        Ok(Request::Login(player)) => match service.login(&player) {
            Ok(issued) => success(&mut stream, &issued, false),
            Err(e) => failure(&mut stream, e, head),
        },
        Ok(Request::Presentation(token)) => private(&mut stream, service.presentation(&token)),
        Ok(Request::Release(token, target)) => {
            private(&mut stream, service.release(&token, target))
        }
        Ok(Request::Logout(token)) => match service.logout(&token) {
            Ok(()) => Ok(stream.write_all(
                b"HTTP/1.1 204 No Content\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
            )?),
            Err(e) => failure(&mut stream, e, head),
        },
        Err(e) => failure(&mut stream, e, head),
    }
}

fn private(stream: &mut TcpStream, result: Result<Vec<u8>, Error>) -> anyhow::Result<()> {
    match result {
        Ok(bytes) => send_response(
            stream,
            200,
            reason(200),
            "application/json; charset=utf-8",
            &bytes,
            "private, no-store",
            true,
        ),
        Err(e) => failure(stream, e, false),
    }
}
