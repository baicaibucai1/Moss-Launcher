use mossbridge_protocol::v2::presentation::{
    Announcement, ImageRef, MAX_ANNOUNCEMENT_BODY_BYTES, MAX_ANNOUNCEMENT_TITLE_BYTES,
    MAX_ANNOUNCEMENTS, MAX_COVER_BYTES, MAX_COVER_HEIGHT, MAX_COVER_WIDTH, MAX_ICON_BYTES,
    MAX_ICON_HEIGHT, MAX_ICON_WIDTH, MAX_PRESENTATION_BYTES, Presentation, parse_presentation,
};
use serde_json::{Value, json};

const FIXTURE: &[u8] = include_bytes!("fixtures/v2/presentation.json");

fn fixture_value() -> Value {
    serde_json::from_slice(FIXTURE).unwrap()
}

fn parse_value(value: &Value) -> anyhow::Result<Presentation> {
    parse_presentation(&serde_json::to_vec(value).unwrap())
}

fn image() -> ImageRef {
    ImageRef {
        sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".into(),
        mime: "image/png".into(),
        size: 1024,
        width: 64,
        height: 64,
    }
}

fn announcement(id: &str) -> Announcement {
    Announcement {
        id: id.into(),
        revision: 1,
        title: "公告".into(),
        body: "正文".into(),
        published_at: 100,
        expires_at: Some(200),
    }
}

fn filler_presentation(extra_bytes: usize) -> Presentation {
    let mut sizes = vec![1_usize; MAX_ANNOUNCEMENTS];
    for index in 0..extra_bytes {
        sizes[index % MAX_ANNOUNCEMENTS] += 1;
    }
    Presentation {
        display_name: "test".into(),
        icon: None,
        cover: None,
        announcements: sizes
            .into_iter()
            .enumerate()
            .map(|(index, size)| Announcement {
                id: format!("notice{index}"),
                revision: 1,
                title: "t".into(),
                body: "x".repeat(size),
                published_at: 100,
                expires_at: None,
            })
            .collect(),
    }
}

fn presentation_at_encoded_size(target: usize) -> Presentation {
    let maximum = MAX_ANNOUNCEMENTS * (MAX_ANNOUNCEMENT_BODY_BYTES - 1);
    let mut low = 0;
    let mut high = maximum;
    while low <= high {
        let middle = low + (high - low) / 2;
        let presentation = filler_presentation(middle);
        let size = serde_json::to_vec(&presentation).unwrap().len();
        match size.cmp(&target) {
            std::cmp::Ordering::Less => low = middle + 1,
            std::cmp::Ordering::Greater => {
                if middle == 0 {
                    panic!("base presentation is too large");
                }
                high = middle - 1;
            }
            std::cmp::Ordering::Equal => return presentation,
        }
    }
    panic!("could not construct an exact encoded size");
}

#[test]
fn fixture_round_trips_and_empty_announcements_are_valid() {
    let presentation = parse_presentation(FIXTURE).unwrap();
    presentation.validate().unwrap();
    assert_eq!(presentation.display_name, "星野生存");
    assert_eq!(presentation.icon.as_ref().unwrap().mime, "image/png");
    assert_eq!(presentation.cover.as_ref().unwrap().mime, "image/jpeg");
    assert_eq!(presentation.announcements.len(), 2);
    assert_eq!(
        serde_json::to_value(&presentation).unwrap(),
        fixture_value()
    );
    let serialized = presentation.encode().unwrap();
    assert_eq!(parse_presentation(&serialized).unwrap(), presentation);

    let mut empty = fixture_value();
    empty["announcements"] = json!([]);
    let empty = parse_value(&empty).unwrap();
    assert!(empty.announcements.is_empty());
    empty.validate().unwrap();
}

#[test]
fn root_and_nested_values_must_be_named_objects() {
    for invalid in [
        json!([]),
        json!(["星野生存", null, [], []]),
        json!("text"),
        json!(null),
    ] {
        assert!(parse_value(&invalid).is_err(), "accepted root {invalid}");
    }

    let mut root = fixture_value();
    root["icon"] = json!(["sha256", "image/png", 1, 1, 1]);
    assert!(parse_value(&root).is_err());

    let mut root = fixture_value();
    root["announcements"] = json!([["season-1", 1, "title", "body", 100, null]]);
    assert!(parse_value(&root).is_err());
}

#[test]
fn unknown_duplicate_null_and_trailing_fields_are_rejected() {
    for field in ["url", "path", "script", "html", "command", "future"] {
        let mut root = fixture_value();
        root[field] = json!("https://example.invalid/");
        assert!(parse_value(&root).is_err(), "accepted root field {field}");
    }
    let mut root = fixture_value();
    root["cover"]["url"] = json!("https://example.invalid/cover.png");
    assert!(parse_value(&root).is_err());
    let mut root = fixture_value();
    root["announcements"][0]["href"] = json!("javascript:alert(1)");
    assert!(parse_value(&root).is_err());

    let mut root = fixture_value();
    root["icon"] = Value::Null;
    assert!(parse_value(&root).is_err());
    let mut root = fixture_value();
    root["cover"] = Value::Null;
    assert!(parse_value(&root).is_err());
    let mut root = fixture_value();
    root["announcements"][0]["expiresAt"] = Value::Null;
    assert!(parse_value(&root).is_err());

    let duplicate = String::from_utf8(FIXTURE.to_vec()).unwrap().replace(
        "\"displayName\":",
        "\"displayName\": \"x\", \"displayName\":",
    );
    assert!(parse_presentation(duplicate.as_bytes()).is_err());
    assert!(parse_presentation(&[FIXTURE, br#"{}"#].concat()).is_err());
}

#[test]
fn presentation_size_is_capped_before_parsing() {
    assert_eq!(MAX_PRESENTATION_BYTES, 65_536);
    let mut full = FIXTURE.to_vec();
    full.resize(MAX_PRESENTATION_BYTES, b' ');
    parse_presentation(&full).unwrap();
    full.push(b' ');
    assert!(parse_presentation(&full).is_err());
}

#[test]
fn publisher_encode_enforces_the_exact_serialized_size_ceiling() {
    let boundary = presentation_at_encoded_size(MAX_PRESENTATION_BYTES);
    let bytes = boundary.encode().unwrap();
    assert_eq!(bytes.len(), MAX_PRESENTATION_BYTES);
    assert_eq!(parse_presentation(&bytes).unwrap(), boundary);

    let oversized = presentation_at_encoded_size(MAX_PRESENTATION_BYTES + 1);
    let error = oversized.encode().unwrap_err();
    assert!(format!("{error:#}").contains("64 KiB"));
    assert!(oversized.validate().is_err());
}

#[test]
fn aggregate_announcement_payload_is_rejected_at_publication() {
    let presentation = Presentation {
        display_name: "large".into(),
        icon: None,
        cover: None,
        announcements: (0..MAX_ANNOUNCEMENTS)
            .map(|index| Announcement {
                id: format!("notice{index}"),
                revision: 1,
                title: "title".into(),
                body: "x".repeat(MAX_ANNOUNCEMENT_BODY_BYTES),
                published_at: 100,
                expires_at: None,
            })
            .collect(),
    };
    assert!(presentation.validate().is_err());
    assert!(presentation.encode().is_err());
}

#[test]
fn encoded_size_counts_utf8_and_json_escapes() {
    let presentation = Presentation {
        display_name: "é".repeat(100),
        icon: None,
        cover: None,
        announcements: vec![Announcement {
            id: "notice".into(),
            revision: 1,
            title: "title".into(),
            body: "x\n".repeat(1_500),
            published_at: 100,
            expires_at: None,
        }],
    };
    let bytes = presentation.encode().unwrap();
    assert!(bytes.len() > 4_000);
    assert!(bytes.windows(2).any(|window| window == b"\\n"));
    assert_eq!(parse_presentation(&bytes).unwrap(), presentation);
}

#[test]
fn display_name_and_announcement_text_use_byte_limits_and_plain_text_rules() {
    let mut root = fixture_value();
    root["displayName"] = json!("é".repeat(100));
    parse_value(&root).unwrap();
    for invalid in [
        json!(""),
        json!(" "),
        json!(" leading"),
        json!("trailing "),
        json!("line\nbreak"),
        json!("é".repeat(101)),
    ] {
        root["displayName"] = invalid;
        assert!(parse_value(&root).is_err());
    }

    let mut root = fixture_value();
    root["announcements"][0]["title"] = json!("a".repeat(MAX_ANNOUNCEMENT_TITLE_BYTES));
    parse_value(&root).unwrap();
    root["announcements"][0]["title"] = json!("a".repeat(MAX_ANNOUNCEMENT_TITLE_BYTES + 1));
    assert!(parse_value(&root).is_err());
    root["announcements"][0]["title"] = json!("中".repeat(54));
    assert!(parse_value(&root).is_err());

    let mut root = fixture_value();
    root["announcements"][0]["body"] = json!("a\nb");
    parse_value(&root).unwrap();
    root["announcements"][0]["body"] = json!("a".repeat(MAX_ANNOUNCEMENT_BODY_BYTES));
    parse_value(&root).unwrap();
    for invalid in [
        json!(""),
        json!(" \n "),
        json!("a\r\nb"),
        json!("a\tb"),
        json!("a".repeat(MAX_ANNOUNCEMENT_BODY_BYTES + 1)),
        json!("中".repeat(1366)),
    ] {
        root["announcements"][0]["body"] = invalid;
        assert!(parse_value(&root).is_err());
    }

    let mut root = fixture_value();
    root["announcements"][0]["body"] = json!("<b>plain text</b>");
    assert_eq!(
        parse_value(&root).unwrap().announcements[0].body,
        "<b>plain text</b>"
    );
}

#[test]
fn image_references_enforce_mime_digest_size_and_dimensions() {
    let mut root = fixture_value();
    root["icon"]["mime"] = json!("image/jpeg");
    parse_value(&root).unwrap();
    for invalid in [
        json!("image/jpg"),
        json!("image/svg+xml"),
        json!("text/html"),
        json!("https://example.invalid/icon.png"),
    ] {
        root["icon"]["mime"] = invalid;
        assert!(parse_value(&root).is_err());
    }
    root["icon"]["mime"] = json!("image/png");

    for invalid in [
        json!("A".repeat(64)),
        json!("a".repeat(63)),
        json!("g".repeat(64)),
        json!(""),
    ] {
        root["icon"]["sha256"] = invalid;
        assert!(parse_value(&root).is_err());
    }
    root["icon"]["sha256"] = json!("a".repeat(64));

    for invalid in [json!(0), json!(MAX_ICON_BYTES + 1)] {
        root["icon"]["size"] = invalid;
        assert!(parse_value(&root).is_err());
    }
    for invalid in [json!(0), json!(MAX_ICON_WIDTH + 1)] {
        root["icon"]["width"] = invalid;
        assert!(parse_value(&root).is_err());
    }
    for invalid in [json!(0), json!(MAX_ICON_HEIGHT + 1)] {
        root["icon"]["height"] = invalid;
        assert!(parse_value(&root).is_err());
    }
    root["icon"]["size"] = json!(MAX_ICON_BYTES);
    root["icon"]["width"] = json!(MAX_ICON_WIDTH);
    root["icon"]["height"] = json!(MAX_ICON_HEIGHT);
    parse_value(&root).unwrap();

    root["cover"]["size"] = json!(MAX_COVER_BYTES);
    root["cover"]["width"] = json!(MAX_COVER_WIDTH);
    root["cover"]["height"] = json!(MAX_COVER_HEIGHT);
    parse_value(&root).unwrap();
    root["cover"]["size"] = json!(MAX_COVER_BYTES + 1);
    assert!(parse_value(&root).is_err());
    root["cover"]["size"] = json!(1);
    root["cover"]["width"] = json!(MAX_COVER_WIDTH + 1);
    assert!(parse_value(&root).is_err());
    root["cover"]["width"] = json!(1);
    root["cover"]["height"] = json!(MAX_COVER_HEIGHT + 1);
    assert!(parse_value(&root).is_err());
}

#[test]
fn announcement_ids_revisions_times_and_counts_are_bounded() {
    let mut root = fixture_value();
    root["announcements"] = json!(
        (0..MAX_ANNOUNCEMENTS)
            .map(|index| {
                json!({
                    "id": format!("notice{index}"),
                    "revision": 1,
                    "title": "title",
                    "body": "body",
                    "publishedAt": 100
                })
            })
            .collect::<Vec<_>>()
    );
    parse_value(&root).unwrap();
    root["announcements"].as_array_mut().unwrap().push(json!({
        "id": "extra",
        "revision": 1,
        "title": "title",
        "body": "body",
        "publishedAt": 100
    }));
    assert!(parse_value(&root).is_err());

    let mut root = fixture_value();
    root["announcements"][1]["id"] = root["announcements"][0]["id"].clone();
    assert!(parse_value(&root).is_err());
    for invalid in [
        json!(""),
        json!("_notice"),
        json!("-notice"),
        json!("Upper"),
        json!("notice/value"),
        json!("a".repeat(33)),
    ] {
        let mut root = fixture_value();
        root["announcements"][0]["id"] = invalid;
        assert!(parse_value(&root).is_err());
    }
    let mut root = fixture_value();
    root["announcements"][0]["id"] = json!("a".repeat(32));
    parse_value(&root).unwrap();

    let mut root = fixture_value();
    root["announcements"][0]["revision"] = json!(0);
    assert!(parse_value(&root).is_err());
    root["announcements"][0]["revision"] = json!(1);
    root["announcements"][0]["publishedAt"] = json!(200);
    root["announcements"][0]["expiresAt"] = json!(200);
    assert!(parse_value(&root).is_err());
    root["announcements"][0]["expiresAt"] = json!(201);
    parse_value(&root).unwrap();
}

#[test]
fn visibility_is_start_inclusive_end_exclusive_and_keeps_order() {
    let mut first = announcement("first");
    first.published_at = 100;
    first.expires_at = Some(200);
    let mut second = announcement("second");
    second.published_at = 150;
    second.expires_at = None;
    let presentation = Presentation {
        display_name: "test".into(),
        icon: None,
        cover: None,
        announcements: vec![first, second],
    };
    presentation.validate().unwrap();

    let visible = presentation
        .visible_announcements(150)
        .map(|announcement| announcement.id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(visible, ["first", "second"]);
    let visible = presentation
        .visible_announcements(200)
        .map(|announcement| announcement.id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(visible, ["second"]);
    assert!(presentation.visible_announcements(99).next().is_none());
}

#[test]
fn optional_images_are_omitted_and_validation_can_be_reused_by_publishers() {
    let presentation = Presentation {
        display_name: "发布端".into(),
        icon: None,
        cover: None,
        announcements: vec![announcement("notice")],
    };
    presentation.validate().unwrap();
    let bytes = presentation.encode().unwrap();
    let value = serde_json::from_slice::<Value>(&bytes).unwrap();
    assert!(value.get("icon").is_none());
    assert!(value.get("cover").is_none());
    assert_eq!(parse_value(&value).unwrap(), presentation);

    let invalid = Presentation {
        display_name: "发布端".into(),
        icon: Some(image()),
        cover: None,
        announcements: vec![announcement("notice")],
    };
    let mut invalid = invalid;
    invalid.icon.as_mut().unwrap().width = MAX_ICON_WIDTH + 1;
    assert!(invalid.validate().is_err());
}
