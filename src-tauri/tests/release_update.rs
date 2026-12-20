//! Runs with tools/release/test-update.ps1 against an ephemeral local feed.
//! It never executes the package or opens a window.
use serde_json::json;
use std::{
    fs,
    io::{Read, Write},
    net::TcpListener,
    time::Duration,
};
use tauri::test::{mock_builder, mock_context, noop_assets};
use tauri_plugin_updater::UpdaterExt;

#[test]
#[ignore = "requires an installer signed by tools/release/test-update.ps1"]
fn signed_update_roundtrip() {
    let dir =
        std::path::PathBuf::from(std::env::var_os("MOSS_UPDATE_FIXTURE").expect("missing fixture"));
    let mut feed: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join("latest.json")).unwrap()).unwrap();
    let version = env!("CARGO_PKG_VERSION");
    assert_eq!(feed["version"], version);
    let file_name = format!("Moss_{version}_x64-setup.exe");
    let platform = &feed["platforms"]["windows-x86_64"];
    assert_eq!(
        platform["url"],
        format!(
            "https://github.com/baicaibucai1/Moss-Launcher/releases/download/v{version}/{file_name}"
        )
    );
    assert_eq!(
        platform["signature"],
        fs::read_to_string(dir.join(format!("{file_name}.sig")))
            .unwrap()
            .trim()
    );
    let bytes = fs::read(dir.join(&file_name)).unwrap();
    assert!(bytes.starts_with(b"MZ"));
    let root = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", root.local_addr().unwrap());
    let mut config: serde_json::Value =
        serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
    let plugin = &mut config["plugins"]["updater"];
    assert_eq!(plugin["requireSignedVersion"], true);
    assert_eq!(
        plugin["endpoints"],
        json!([
            "https://github.com/baicaibucai1/Moss-Launcher/releases/latest/download/latest.json"
        ])
    );
    assert_ne!(plugin["dangerousInsecureTransportProtocol"], true);
    let public = fs::read_to_string(dir.parent().unwrap().join("test.key.pub")).unwrap();
    assert_ne!(plugin["pubkey"], public.trim());
    plugin["pubkey"] = json!(public.trim());
    plugin["dangerousInsecureTransportProtocol"] = json!(true);
    plugin["endpoints"] = json!([format!("{base}/latest.json")]);
    let mut context = mock_context(noop_assets());
    context.package_info_mut().version = "0.0.0".parse().unwrap();
    context
        .config_mut()
        .plugins
        .0
        .insert("updater".into(), plugin.clone());
    let app = mock_builder()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .build(context)
        .unwrap();
    let updater = app
        .updater_builder()
        .target("windows-x86_64")
        .timeout(Duration::from_secs(15))
        .no_proxy()
        .build()
        .unwrap();
    feed["platforms"]["windows-x86_64"]["url"] = json!(format!("{base}/{file_name}"));
    let manifest = serde_json::to_vec(&feed).unwrap();
    let package = bytes.clone();
    let sender = std::thread::spawn(move || {
        for (route, data) in [("latest.json", manifest), (file_name.as_str(), package)] {
            let (mut socket, _) = root.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut buf = [0_u8; 1024];
            let mut request = vec![];
            while !request.windows(4).any(|b| b == b"\r\n\r\n") {
                let n = socket.read(&mut buf).unwrap();
                assert!(n > 0 && request.len() < 16384);
                request.extend_from_slice(&buf[..n]);
            }
            assert!(request.starts_with(format!("GET /{route} ").as_bytes()));
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                data.len()
            )
            .unwrap();
            socket.write_all(&data).unwrap();
        }
    });
    tauri::async_runtime::block_on(async {
        let update = updater.check().await.unwrap().unwrap();
        assert_eq!(update.version, version);
        let mut downloaded = update.download(|_, _| {}, || {}).await.unwrap();
        assert_eq!(downloaded, bytes);
        sender.join().unwrap();
        downloaded[0] ^= 1;
        assert!(update.verify(&downloaded).is_err());
        feed["version"] = json!("99.98.97");
        match updater.restore_update(feed.clone()) {
            Ok(Some(other)) => assert!(other.verify(&bytes).is_err()),
            Err(_) => {}
            Ok(None) => panic!("expected a newer release"),
        }
        feed["version"] = json!("0.0.0");
        assert!(updater.restore_update(feed).unwrap().is_none());
    });
}
