use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::process::{Command, Output};
use std::time::Duration;

const DESCRIPTOR: &str =
    include_str!("../../../crates/mossbridge-protocol/tests/fixtures/v2/discovery.json");
const MIXED: &str =
    include_str!("../../../crates/mossbridge-protocol/tests/fixtures/v2/mixed.json");
const SERVER_ID: &str = "7ce348fb-b8b9-4253-9e37-7a54f52f9130";
const OTHER_ID: &str = "7ce348fb-b8b9-4253-9e37-7a54f52f9131";

fn discover(origin: &str, flags: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_launcher-cli"))
        .args(["server", "discover", origin])
        .args(flags)
        .env("MOSSBRIDGE_PROXY", "http://127.0.0.1:0")
        .output()
        .unwrap()
}

fn serve_once(status: &str, headers: &str, body: &str, flags: &[&str]) -> Output {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let response = format!("HTTP/1.1 {status}\r\nConnection: close\r\n{headers}\r\n\r\n{body}");
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        // Close the listener before replying. A redirect or fallback to the same
        // service would turn into a connection error instead of the expected failure.
        drop(listener);
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut lines = BufReader::new(&stream).lines();
        assert_eq!(lines.next().unwrap().unwrap(), "GET /v2/server HTTP/1.1");
        let headers = lines
            .map(Result::unwrap)
            .take_while(|line| !line.is_empty())
            .map(|line| line.to_ascii_lowercase())
            .collect::<Vec<_>>();
        assert!(
            headers
                .iter()
                .any(|header| header == "accept: application/json")
        );
        assert!(!headers.iter().any(|header| header.starts_with("authorization:") || header.starts_with("cookie:")));
        stream.write_all(response.as_bytes()).unwrap();
    });
    let output = discover(&origin, flags);
    // Ensure an early CLI failure cannot leave the calling test waiting in accept().
    if !server.is_finished() {
        let _ = std::net::TcpStream::connect(origin.trim_start_matches("http://"));
    }
    server.join().unwrap();
    output
}

fn json(output: Output, success: bool) -> Value {
    assert_eq!(output.status.success(), success, "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let payload: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(payload["ok"], success);
    payload
}

#[test]
fn returns_a_validated_public_descriptor_in_json_or_text() {
    let headers = "Content-Type: application/json; charset=utf-8";
    let data = json(
        serve_once(
            "200 OK",
            headers,
            DESCRIPTOR,
            &["--json", "--expect-server-id", SERVER_ID],
        ),
        true,
    );
    assert_eq!(
        data["result"],
        serde_json::from_str::<Value>(DESCRIPTOR).unwrap()
    );
    assert!(data.get("task").is_none());

    let text = serve_once("200 OK", headers, MIXED, &["--json=false"]);
    assert!(text.status.success());
    let stdout = String::from_utf8(text.stdout).unwrap();
    assert!(stdout.contains(SERVER_ID));
    assert!(stdout.contains("play.example.com:25565"));
    assert!(stdout.contains("Admission"));
}

#[test]
fn refuses_server_identity_changes() {
    let failure = json(
        serve_once(
            "200 OK",
            "Content-Type: application/json",
            DESCRIPTOR,
            &["--expect-server-id", OTHER_ID, "--json"],
        ),
        false,
    );
    assert_eq!(failure["error"]["code"], "security");
    assert!(failure.get("result").is_none());
}

#[test]
fn refuses_redirects_invalid_status_and_invalid_descriptors_without_fallback() {
    let unsupported = DESCRIPTOR.replace("\"protocolVersion\": 2", "\"protocolVersion\": 3");
    let mime = "Content-Type: application/json";
    for (status, headers, body, error) in [
        ("302 Found", "Location: /manifest.json", "", "security"),
        ("404 Not Found", mime, "{}", "not_found"),
        ("206 Partial Content", mime, DESCRIPTOR, "network"),
        (
            "200 OK",
            "Content-Type: text/html",
            DESCRIPTOR,
            "unsupported",
        ),
        ("200 OK", mime, &unsupported, "unsupported"),
        ("200 OK", mime, "not json", "unsupported"),
    ] {
        let result = json(serve_once(status, headers, body, &["--json"]), false);
        assert_eq!(result["error"]["code"], error, "{result}");
    }
}

#[test]
fn caps_reads_even_without_a_content_length() {
    let body = format!("{DESCRIPTOR}{}", " ".repeat(16 * 1024 - DESCRIPTOR.len()));
    let mime = "Content-Type: application/json";
    json(serve_once("200 OK", mime, &body, &["--json"]), true);
    for headers in [
        mime,
        "Content-Type: application/json\r\nContent-Length: 16385",
    ] {
        let failure = json(
            serve_once("200 OK", headers, &format!("{body} "), &["--json"]),
            false,
        );
        assert_eq!(failure["error"]["code"], "size_mismatch");
    }
}

#[test]
fn invalid_inputs_do_not_echo_sensitive_values() {
    for args in [
        &["https://user:private@example.com"][..],
        &["https://example.com?token=private"],
        &["https://example.com", "--expect-server-id", "private"],
        &[
            "https://example.com",
            "--expect-server-id",
            SERVER_ID,
            "--expect-server-id",
            OTHER_ID,
        ],
        &["https://example.com", "--root", "private"],
        &["https://example.com", "private"],
        &["--json"],
    ] {
        let output = discover(args[0], &[&args[1..], &["--json"]].concat());
        let data = json(output, false);
        assert!(!data.to_string().contains("private"));
        assert_ne!(data["error"]["code"], "network");
    }
}
