use launcher_core::diagnostic_preview::{
    ApprovedReport, Context, DiagnosticKind, MAX_DIAGNOSTIC_INPUT_BYTES, Preview, Request,
    prepare_preview,
};

const SERVER_ID: &str = "7ce348fb-b8b9-4253-9e37-7a54f52f9130";
const NOW: u64 = 1_800_000_000;

fn context() -> Context {
    Context::new(
        "https://example.com/",
        SERVER_ID,
        "subject-account-1",
        "instance-1",
    )
    .unwrap()
}

fn request(kind: DiagnosticKind) -> Request {
    Request::new(
        "request-001",
        kind,
        "玩家主动提交崩溃诊断",
        NOW + 3_600,
        64 * 1024,
        3,
    )
    .unwrap()
}

fn sensitive_log() -> Vec<u8> {
    br#"[12:00:00] [INFO] Minecraft version: 1.21.1
[12:00:01] [INFO] Java version: 21.0.13
[12:00:02] [INFO] NeoForge version: 21.1.268
Exception in thread "PlayerAlice" java.lang.NullPointerException: token=SUPER_SECRET
Caused by: com.example.mod.LoadFailure: alice@example.com
    at com.example.mod.Main.tick(Main.java:42)
    at com.example.mod.Main.<init>(Main.java:17)
[12:00:03] [INFO] player alice@example.com connected from 10.12.34.56
[12:00:04] [INFO] Authorization: Bearer TOPSECRETTOKEN
[12:00:05] [INFO] C:\Users\Alice\Documents\secret.log
[12:00:06] [INFO] Starting Minecraft
[12:00:07] [INFO] Loaded 42 mods
"#
    .to_vec()
}

fn make_preview() -> Preview {
    prepare_preview(
        context(),
        request(DiagnosticKind::CrashReport),
        &sensitive_log(),
        NOW,
    )
    .unwrap()
}

#[test]
fn sanitizes_sensitive_mixed_lines_and_rejects_unknown_lines() {
    let preview = make_preview();
    let text = preview.text();

    assert!(text.contains("Minecraft version: 1.21.1"));
    assert!(text.contains("Java version: 21.0.13"));
    assert!(text.contains("NeoForge version: 21.1.268"));
    assert!(text.contains("java.lang.NullPointerException"));
    assert!(text.contains("Caused by: com.example.mod.LoadFailure"));
    assert!(text.contains("at com.example.mod.Main.tick(Main.java:42)"));
    assert!(text.contains("at com.example.mod.Main.<init>(Main.java:17)"));
    assert!(text.contains("Starting Minecraft"));
    assert!(text.contains("Loaded 42 mods"));

    for secret in [
        "SUPER_SECRET",
        "TOPSECRETTOKEN",
        "alice@example.com",
        "10.12.34.56",
        "Alice",
        "C:\\Users",
        "Authorization",
        "Bearer",
    ] {
        assert!(!text.contains(secret), "leaked {secret}: {text}");
    }
    assert!(!text.contains("PlayerAlice"));
    assert!(!text.contains("NullPointerException:"));
}

#[test]
fn reported_chat_and_ip_disguised_versions_keep_only_the_fixed_line() {
    let input = b"Starting Minecraft\n[CHAT] Minecraft version: AliceExample\nJava version: 192.0.2.42\nplayer.example: hello\n";
    let preview = prepare_preview(
        context(),
        request(DiagnosticKind::LauncherLogExcerpt),
        input,
        NOW,
    )
    .unwrap();
    assert_eq!(preview.text(), "Starting Minecraft\n");
}

#[test]
fn version_and_exception_allowlists_are_strict_but_keep_valid_values() {
    let input = format!(
        "Java version: 21.0.13\nMinecraft version: 24w14a\nMinecraft version: 1.21.1-pre1\nNeoForge version: 21.1.268\nFabric Loader: 0.16.14\njava.lang.NullPointerException\nAlice.Example\nCaused by: java.lang.SecurityException: access denied\nCaused by: java.lang.SecurityException: {}=TOPSECRET\n[CHAT] Minecraft version: 1.21.1\nIPv6 Java version: 2001:db8::1\n",
        concat!("pass", "word")
    );
    let preview = prepare_preview(
        context(),
        request(DiagnosticKind::CrashReport),
        input.as_bytes(),
        NOW,
    )
    .unwrap();
    let text = preview.text();
    assert!(text.contains("Java version: 21.0.13"));
    assert!(text.contains("Minecraft version: 24w14a"));
    assert!(text.contains("Minecraft version: 1.21.1-pre1"));
    assert!(text.contains("NeoForge version: 21.1.268"));
    assert!(text.contains("Fabric Loader: 0.16.14"));
    assert!(text.contains("java.lang.NullPointerException"));
    assert!(text.contains("Caused by: java.lang.SecurityException"));
    assert!(!text.contains("Alice.Example"));
    assert!(!text.contains("TOPSECRET"));
    assert!(!text.contains("2001:db8"));
    assert!(!text.lines().any(|line| line == "Minecraft version: 1.21.1"));
}

#[test]
fn regression_year_based_versions_keep_only_recognized_minecraft_formats() {
    let expected = concat!(
        "Minecraft version: 26.1\n",
        "Minecraft version: 26.1.2\n",
        "Minecraft version: 26.1.2-rc-1\n",
        "Minecraft version: 26.4-pre-3\n",
        "Minecraft version: 26.4-snapshot-10\n",
    );
    let mut input = expected.to_owned();
    for invalid in [
        "26.Alice",
        "26.1-AliceExample",
        "26.1-pre-",
        "26.1-snapshot-Alice",
        "26.1.2.3",
        "192.0.2.42",
        "26.1-rc1",
        "26.123456789",
        "26.1-rc-123456789",
    ] {
        input.push_str(&format!("Minecraft version: {invalid}\n"));
    }
    input.push_str("[CHAT] Minecraft version: 26.1\n");
    let preview = prepare_preview(
        context(),
        request(DiagnosticKind::CrashReport),
        input.as_bytes(),
        NOW,
    )
    .unwrap();
    assert_eq!(preview.text(), expected);
}

#[test]
fn launcher_version_accepts_both_brand_names_with_numeric_versions_only() {
    let preview = prepare_preview(
        context(),
        request(DiagnosticKind::CrashReport),
        b"Moss version: 0.1.4\nMossbridge version: 0.1.3\nMoss version: 1.PlayerName\n",
        NOW,
    )
    .unwrap();
    assert!(preview.text().contains("Moss version: 0.1.4"));
    assert!(preview.text().contains("Mossbridge version: 0.1.3"));
    assert!(!preview.text().contains("PlayerName"));
}

#[test]
fn numeric_version_cores_reject_mixed_arbitrary_names() {
    let valid = b"Minecraft version: 1.21.1\nMinecraft version: 24w14a\nMinecraft version: 1.21.1-pre1\nMinecraft version: 1.21.1-rc1\nJava version: 21.0.4\nJava version: 17.0.12\nJava version: 1.8.0_421\nFabric Loader: 0.16.10\nFabric Loader: 0.16.10-beta.1\nNeoForge version: 21.1.268\nForge version: 1.20.1-47.2.0\n";
    let preview =
        prepare_preview(context(), request(DiagnosticKind::CrashReport), valid, NOW).unwrap();
    let text = preview.text();
    for expected in [
        "Minecraft version: 1.21.1",
        "Minecraft version: 24w14a",
        "Minecraft version: 1.21.1-pre1",
        "Minecraft version: 1.21.1-rc1",
        "Java version: 21.0.4",
        "Java version: 17.0.12",
        "Java version: 1.8.0_421",
        "Fabric Loader: 0.16.10",
        "Fabric Loader: 0.16.10-beta.1",
        "NeoForge version: 21.1.268",
        "Forge version: 1.20.1-47.2.0",
    ] {
        assert!(text.contains(expected), "missing {expected}");
    }

    let invalid = b"Java version: 7AliceExample\nMinecraft version: 1.AliceExample\nFabric Loader: 2AliceExample\nForge version: 123PlayerName\nJava version: 192.0.2.42\nMinecraft version: 1.21.1-AliceExample\n";
    let preview = prepare_preview(
        context(),
        request(DiagnosticKind::CrashReport),
        invalid,
        NOW,
    )
    .unwrap_err();
    assert!(format!("{preview:#}").contains("no safe diagnostic content"));
}

#[test]
fn preview_is_immutable_after_the_source_buffer_changes() {
    let mut input = sensitive_log();
    let preview =
        prepare_preview(context(), request(DiagnosticKind::CrashReport), &input, NOW).unwrap();
    let before = preview.text().as_bytes().to_vec();

    input.fill(b'X');
    assert_eq!(preview.text().as_bytes(), before);
}

#[test]
fn approval_and_consumption_deliver_exactly_the_preview_bytes_once() {
    let preview = make_preview();
    let expected = context();
    let request_id = preview.request().request_id().to_owned();
    let digest = preview.sha256().to_owned();
    let shown = preview.text().as_bytes().to_vec();
    let shown_len = preview.byte_len();

    let mut report: ApprovedReport = preview
        .approve(&expected, &request_id, &digest, NOW + 1)
        .unwrap();
    assert_eq!(report.origin(), "https://example.com");
    assert_eq!(report.server_id(), SERVER_ID);
    assert_eq!(report.subject_id(), "subject-account-1");
    assert_eq!(report.instance_id(), "instance-1");
    assert_eq!(report.request_id(), request_id);
    assert_eq!(report.kind(), DiagnosticKind::CrashReport);
    assert_eq!(report.sha256(), digest);
    assert_eq!(report.expires_at(), NOW + 3_600);
    assert_eq!(report.retention_days(), 3);
    assert_eq!(report.byte_len(), shown_len);
    assert!(!report.consumed());

    let delivered = report
        .consume(&context(), &request_id, &digest, NOW + 2)
        .unwrap();
    assert_eq!(delivered.as_bytes(), shown);
    assert!(report.consumed());

    let repeated = report
        .consume(&context(), &request_id, &digest, NOW + 3)
        .unwrap_err();
    assert!(format!("{repeated:#}").contains("already consumed"));
}

#[test]
fn changed_context_request_or_digest_invalidates_approval() {
    let cases = [
        Context::new(
            "https://other.example/",
            SERVER_ID,
            "subject-account-1",
            "instance-1",
        )
        .unwrap(),
        Context::new(
            "https://example.com/",
            SERVER_ID,
            "subject-account-2",
            "instance-1",
        )
        .unwrap(),
        Context::new(
            "https://example.com/",
            SERVER_ID,
            "subject-account-1",
            "instance-2",
        )
        .unwrap(),
    ];
    for changed in cases {
        let preview = make_preview();
        let digest = preview.sha256().to_owned();
        let error = preview
            .approve(&changed, "request-001", &digest, NOW)
            .unwrap_err();
        assert!(format!("{error:#}").contains("context changed"));
    }

    let preview = make_preview();
    let digest = preview.sha256().to_owned();
    assert!(
        preview
            .approve(&context(), "request-other", &digest, NOW)
            .is_err()
    );

    let preview = make_preview();
    assert!(
        preview
            .approve(&context(), "request-001", &"0".repeat(64), NOW)
            .is_err()
    );
}

#[test]
fn failed_consumption_permanently_invalidates_authorization() {
    let preview = make_preview();
    let digest = preview.sha256().to_owned();
    let mut report = preview
        .approve(&context(), "request-001", &digest, NOW)
        .unwrap();
    let other_instance = Context::new(
        "https://example.com/",
        SERVER_ID,
        "subject-account-1",
        "instance-2",
    )
    .unwrap();

    assert!(
        report
            .consume(&other_instance, "request-001", &digest, NOW + 1)
            .is_err()
    );
    assert!(report.invalidated());
    assert_eq!(report.byte_len(), 0);
    assert!(
        report
            .consume(&context(), "request-001", &digest, NOW + 2)
            .is_err()
    );

    let preview = make_preview();
    let digest = preview.sha256().to_owned();
    let mut report = preview
        .approve(&context(), "request-001", &digest, NOW)
        .unwrap();
    assert!(
        report
            .consume(&context(), "request-001", &"0".repeat(64), NOW + 1)
            .is_err()
    );
    assert!(
        report
            .consume(&context(), "request-001", &digest, NOW + 2)
            .is_err()
    );

    let preview = make_preview();
    let digest = preview.sha256().to_owned();
    let mut report = preview
        .approve(&context(), "request-001", &digest, NOW)
        .unwrap();
    assert!(
        report
            .consume(&context(), "request-other", &digest, NOW + 1)
            .is_err()
    );
    assert!(
        report
            .consume(&context(), "request-001", &digest, NOW + 2)
            .is_err()
    );

    let preview = make_preview();
    let digest = preview.sha256().to_owned();
    let mut report = preview
        .approve(&context(), "request-001", &digest, NOW)
        .unwrap();
    assert!(
        report
            .consume(&context(), "request-001", &digest, NOW + 3_600)
            .is_err()
    );
    assert!(
        report
            .consume(&context(), "request-001", &digest, NOW + 1)
            .is_err()
    );

    let preview = make_preview();
    let digest = preview.sha256().to_owned();
    let mut report = preview
        .approve(&context(), "request-001", &digest, NOW)
        .unwrap();
    report.revoke();
    assert!(report.invalidated());
    assert_eq!(report.byte_len(), 0);
    assert!(
        report
            .consume(&context(), "request-001", &digest, NOW + 1)
            .is_err()
    );
}

#[test]
fn expiry_is_checked_before_preview_and_before_delivery() {
    let expired_request = Request::new(
        "request-002",
        DiagnosticKind::LauncherLogExcerpt,
        "check",
        NOW + 60,
        1024,
        1,
    )
    .unwrap();
    assert!(
        prepare_preview(
            context(),
            expired_request,
            b"Starting Minecraft\n",
            NOW + 60
        )
        .is_err()
    );

    let too_long = Request::new(
        "request-003",
        DiagnosticKind::LauncherLogExcerpt,
        "check",
        NOW + 24 * 60 * 60 + 1,
        1024,
        1,
    )
    .unwrap();
    assert!(prepare_preview(context(), too_long, b"Starting Minecraft\n", NOW).is_err());

    let preview = make_preview();
    let digest = preview.sha256().to_owned();
    assert!(
        preview
            .approve(&context(), "request-001", &digest, NOW + 3_600)
            .is_err()
    );

    let preview = make_preview();
    let digest = preview.sha256().to_owned();
    let mut report = preview
        .approve(&context(), "request-001", &digest, NOW + 3_599)
        .unwrap();
    assert!(
        report
            .consume(&context(), "request-001", &digest, NOW + 3_600)
            .is_err()
    );
    assert!(!report.consumed());
}

#[test]
fn rejects_invalid_utf8_controls_binary_and_fully_filtered_input() {
    for input in [
        vec![0xff, b'a'],
        b"Starting Minecraft\0".to_vec(),
        "Starting Minecraft\u{202e}".as_bytes().to_vec(),
        b"alice@example.com said: hello\nhttps://example.com/private".to_vec(),
        b"C:\\Users\\Alice\\latest.log".to_vec(),
    ] {
        assert!(
            prepare_preview(context(), request(DiagnosticKind::CrashReport), &input, NOW).is_err(),
            "{input:?}"
        );
    }
}

#[test]
fn enforces_input_output_and_request_bounds_without_truncation() {
    let oversized = vec![b'A'; MAX_DIAGNOSTIC_INPUT_BYTES + 1];
    assert!(
        prepare_preview(
            context(),
            request(DiagnosticKind::CrashReport),
            &oversized,
            NOW
        )
        .is_err()
    );

    let tight = Request::new(
        "request-004",
        DiagnosticKind::CrashReport,
        "check",
        NOW + 60,
        8,
        1,
    )
    .unwrap();
    assert!(prepare_preview(context(), tight, b"Starting Minecraft\n", NOW).is_err());

    assert!(
        Request::new(
            "request-005",
            DiagnosticKind::CrashReport,
            "check",
            NOW + 60,
            0,
            1,
        )
        .is_err()
    );
    assert!(
        Request::new(
            "request-006",
            DiagnosticKind::CrashReport,
            "check",
            NOW + 60,
            1,
            0,
        )
        .is_err()
    );
}

#[test]
fn rejects_invalid_contexts_and_request_metadata() {
    for origin in [
        "http://example.com",
        "https://user@example.com",
        "https://example.com/path",
        "https://example.com?query=1",
        "play.example.com:25565",
    ] {
        assert!(Context::new(origin, SERVER_ID, "subject", "instance").is_err());
    }
    assert!(Context::new("http://127.0.0.1:35384", SERVER_ID, "subject", "instance").is_ok());
    assert!(
        Context::new(
            "https://example.com",
            "not-a-server-id",
            "subject",
            "instance"
        )
        .is_err()
    );
    assert!(Context::new("https://example.com", SERVER_ID, "", "instance").is_err());
    assert!(Request::new("", DiagnosticKind::CrashReport, "check", NOW + 60, 1024, 1,).is_err());
    assert!(
        Request::new(
            "request",
            DiagnosticKind::CrashReport,
            "line\nbreak",
            NOW + 60,
            1024,
            1,
        )
        .is_err()
    );
}

#[test]
fn rejection_is_side_effect_free_and_debug_output_is_redacted() {
    let request_debug = format!(
        "{:?}",
        Request::new(
            "request-debug",
            DiagnosticKind::CrashReport,
            "REASON_SECRET",
            NOW + 60,
            1024,
            1,
        )
        .unwrap()
    );
    assert!(!request_debug.contains("REASON_SECRET"));

    let preview = make_preview();
    let preview_debug = format!("{preview:?}");
    for secret in [
        "SUPER_SECRET",
        "TOPSECRETTOKEN",
        "alice@example.com",
        "C:\\Users",
    ] {
        assert!(!preview_debug.contains(secret));
    }
    preview.reject();

    let request = Request::new(
        "request-debug-2",
        DiagnosticKind::CrashReport,
        "check",
        NOW + 60,
        1024,
        1,
    )
    .unwrap();
    let error = prepare_preview(context(), request, b"invalid\0TOPSECRETTOKEN", NOW).unwrap_err();
    assert!(!format!("{error:#}").contains("TOPSECRETTOKEN"));

    let preview = make_preview();
    let digest = preview.sha256().to_owned();
    let report = preview
        .approve(&context(), "request-001", &digest, NOW)
        .unwrap();
    let report_debug = format!("{report:?}");
    assert!(!report_debug.contains("SUPER_SECRET"));
    assert!(!report_debug.contains("alice@example.com"));
}
