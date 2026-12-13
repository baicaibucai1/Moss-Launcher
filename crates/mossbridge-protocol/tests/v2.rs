use mossbridge_protocol::v2::{
    AdmissionPolicy, DISCOVERY_PATH, EntryPolicy, ErrorResponse, IdentityKind,
    MAX_DESCRIPTOR_BYTES, PROTOCOL_VERSION, ReleaseRef, ServerDescriptor, parse_descriptor,
    release_owner, validate_server_id,
};
use serde_json::{Value, json};

const DISCOVERY: &[u8] = include_bytes!("fixtures/v2/discovery.json");
const MIXED: &[u8] = include_bytes!("fixtures/v2/mixed.json");
const SERVER_ID: &str = "7ce348fb-b8b9-4253-9e37-7a54f52f9130";

fn parse_json(value: &Value) -> anyhow::Result<ServerDescriptor> {
    parse_descriptor(&serde_json::to_vec(value)?)
}

#[test]
fn discovery_and_mixed_samples_round_trip_without_enabling_implicit_sessions() {
    assert_eq!(DISCOVERY_PATH, "/v2/server");
    assert_eq!(PROTOCOL_VERSION, 2);
    for bytes in [DISCOVERY, MIXED] {
        let descriptor = parse_descriptor(bytes).unwrap();
        assert_eq!(descriptor.server_id, SERVER_ID);
        assert_eq!(
            serde_json::to_value(&descriptor).unwrap(),
            serde_json::from_slice::<Value>(bytes).unwrap()
        );
    }
    let discovery = parse_descriptor(DISCOVERY).unwrap();
    assert!(discovery.admission.is_none());
    assert!(discovery.capabilities.is_empty());
    assert_eq!(
        parse_descriptor(MIXED).unwrap().admission,
        Some(AdmissionPolicy {
            offline: EntryPolicy::Invite,
            official: EntryPolicy::Open,
        })
    );
    assert_eq!(json!(IdentityKind::Offline), "offline");
    assert_eq!(json!(IdentityKind::Official), "official");
}

#[test]
fn parsing_bounds_input_and_requires_a_single_v2_descriptor_object() {
    assert_eq!(MAX_DESCRIPTOR_BYTES, 16384);
    let mut full = DISCOVERY.to_vec();
    full.resize(MAX_DESCRIPTOR_BYTES, b' ');
    parse_descriptor(&full).unwrap();
    full.push(b' ');
    assert!(parse_descriptor(&full).is_err());
    assert!(parse_descriptor(&[DISCOVERY, MIXED].concat()).is_err());
    let duplicate = String::from_utf8(DISCOVERY.to_vec()).unwrap().replace(
        "\"protocolVersion\": 2",
        "\"protocolVersion\": 2, \"protocolVersion\": 2",
    );
    assert!(parse_descriptor(duplicate.as_bytes()).is_err());
    assert!(parse_json(&json!([2, SERVER_ID, "Example", "play.example.com", []])).is_err());
    let mut root: Value = serde_json::from_slice(DISCOVERY).unwrap();
    root["protocolVersion"] = json!(1);
    assert!(parse_json(&root).is_err());
    root["protocolVersion"] = json!(2);
    for field in [
        "serverId",
        "protocolVersion",
        "name",
        "gameAddress",
        "capabilities",
    ] {
        let mut missing = root.clone();
        missing.as_object_mut().unwrap().remove(field);
        assert!(parse_json(&missing).is_err(), "missing {field}");
    }
}

#[test]
fn identity_is_canonical_and_independent_of_game_address() {
    let mut descriptor = parse_descriptor(DISCOVERY).unwrap();
    let owner = release_owner(&descriptor.server_id, "stable").unwrap();
    assert_eq!(owner, format!("server:v2:{SERVER_ID}:stable"));
    descriptor.game_address = "other.example.com:24444".into();
    descriptor.validate().unwrap();
    assert_eq!(
        owner,
        release_owner(&descriptor.server_id, "stable").unwrap()
    );
    assert_ne!(owner, release_owner(&descriptor.server_id, "test").unwrap());
    assert_ne!(
        owner,
        release_owner("7ce348fb-b8b9-4253-9e37-7a54f52f9131", "stable").unwrap()
    );
    for bad in [
        "00000000-0000-0000-0000-000000000000",
        "7CE348FB-B8B9-4253-9E37-7A54F52F9130",
        "7ce348fb:b8b9-4253-9e37-7a54f52f9130",
        "7ce348fb-b8b9-4253-9e37-7a54f52f913g",
        "7ce348fbb8b942539e377a54f52f9130",
        "play.example.com:25565",
        "",
    ] {
        descriptor.server_id = bad.into();
        assert!(validate_server_id(bad).is_err());
        assert!(descriptor.validate().is_err());
        assert!(release_owner(bad, "stable").is_err());
    }
}

#[test]
fn descriptor_rejects_unsafe_names_and_non_game_endpoints() {
    let mut descriptor = parse_descriptor(DISCOVERY).unwrap();
    for good in [
        "play.example.com",
        "localhost:25565",
        "[::1]:25566",
        "127.0.0.1:1",
    ] {
        descriptor.game_address = good.into();
        descriptor.validate().unwrap();
    }
    for bad in [
        "",
        " ",
        " bad.example",
        "bad.example ",
        "bad host:25565",
        "a\r\nb",
        "a\r\n",
        "https://example.com",
        "user:secret@example.com:25565",
        "bad.example/",
        "example.com/path",
        "example.com\\path",
        "bad%2fhost",
        "a?b",
        "a#b",
        "example.com:0",
        "localhost:",
        "[::1]:",
        "localhost:99999",
        "localhost:http",
    ] {
        descriptor.game_address = bad.into();
        assert!(descriptor.validate().is_err(), "accepted {bad:?}");
    }
    descriptor.game_address = "example.com".into();
    descriptor.name = "é".repeat(100);
    descriptor.validate().unwrap();
    for bad in ["", " ", " a", "b ", "a\nb", "a\u{7f}", &"é".repeat(101)] {
        descriptor.name = bad.into();
        assert!(descriptor.validate().is_err(), "accepted name {bad:?}");
    }
}

#[test]
fn extensions_cannot_imply_access_or_change_admission_semantics() {
    let mut descriptor: Value = serde_json::from_slice(DISCOVERY).unwrap();
    descriptor["futureField"] = json!({"color":"blue"});
    descriptor["capabilities"] = json!(["future-v2", "future_1"]);
    let parsed = parse_json(&descriptor).unwrap();
    assert!(parsed.admission.is_none());
    assert_eq!(parsed.capabilities, ["future-v2", "future_1"]);
    assert!(
        serde_json::to_value(&parsed)
            .unwrap()
            .get("futureField")
            .is_none()
    );
    for capabilities in [
        json!(["sessions"]),
        json!(["test", "test"]),
        json!([""]),
        json!(["3d"]),
        json!(["A"]),
        json!(["../foo"]),
        json!(["例"]),
        json!(["x".repeat(33)]),
        json!((0..33).map(|n| format!("feature{n}")).collect::<Vec<_>>()),
    ] {
        descriptor["capabilities"] = capabilities;
        assert!(parse_json(&descriptor).is_err());
    }
    descriptor["capabilities"] = json!([]);
    descriptor["admission"] = Value::Null;
    assert!(parse_json(&descriptor).is_err());
    descriptor["admission"] = json!({"offline":"open","official":"disabled"});
    assert!(parse_json(&descriptor).is_err());
    descriptor["capabilities"] = json!(["sessions"]);
    assert!(parse_json(&descriptor).is_ok());
    descriptor["admission"] = json!({"offline":"disabled","official":"allowlist"});
    assert!(parse_json(&descriptor).is_ok());
    for invalid in [
        Value::Null,
        json!(["open", "disabled"]),
        json!({"offline":"disabled","official":"disabled"}),
        json!({"offline":"open"}),
        json!({"official":"open"}),
        json!({"offline":"unknown","official":"open"}),
        json!({"offline":"open","official":"open","requireInvite":true}),
        json!({"offline":{"open":null},"official":"open"}),
    ] {
        descriptor["admission"] = invalid;
        assert!(
            parse_json(&descriptor).is_err(),
            "accepted {}",
            descriptor["admission"]
        );
    }
}

#[test]
fn release_owners_and_refs_validate_the_same_channel_namespace() {
    let mut release = ReleaseRef {
        channel: "3-season_1".into(),
        revision: "ab".repeat(32),
    };
    release.validate().unwrap();
    release.channel = "a".repeat(32);
    release.validate().unwrap();
    for bad in [
        "",
        "_test",
        "-test",
        ".",
        "prod:test",
        "Test",
        "test/v2",
        "测试",
        &"a".repeat(33),
    ] {
        release.channel = bad.into();
        assert!(release.validate().is_err());
        assert!(release_owner(SERVER_ID, bad).is_err());
    }
    release.channel = "stable".into();
    for revision in [
        "a".repeat(63),
        "a".repeat(65),
        "A".repeat(64),
        "x".repeat(64),
    ] {
        release.revision = revision;
        assert!(release.validate().is_err());
    }
}

#[test]
fn errors_have_a_machine_code_and_a_display_message() {
    let response = ErrorResponse::new("unavailable", "Service unavailable");
    assert_eq!(
        json!(response),
        json!({"error":{"code":"unavailable","message":"Service unavailable"}})
    );
}
