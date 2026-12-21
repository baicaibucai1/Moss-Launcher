//! Render only the synthetic header captured by tools/ui/interaction-smoke.mjs.
//! No visible window, input injection or access to the launcher's WebView profile.
#![cfg(windows)]

use std::{
    fs,
    path::PathBuf,
    sync::mpsc,
    time::{Duration, Instant},
};
use webview2_com::{Microsoft::Web::WebView2::Win32::*, *};
use windows::{
    Win32::{
        Foundation::{POINT, RECT},
        System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
        UI::WindowsAndMessaging::*,
    },
    core::{HSTRING, Interface, PCWSTR, w},
};

#[derive(serde::Deserialize)]
struct Fixture {
    header: String,
    drag: [i32; 3],
    buttons: Vec<[i32; 2]>,
}

fn fixture() -> anyhow::Result<Fixture> {
    let dist = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../dist");
    let index = fs::read_to_string(dist.join("index.html"))?;
    let css = index
        .split("href=\"/assets/")
        .filter_map(|s| s.split('"').next())
        .find(|s| s.starts_with("index-") && s.ends_with(".css"))
        .unwrap();
    let style = fs::read_to_string(dist.join("assets").join(css))?;
    let mut data: Fixture =
        serde_json::from_slice(&fs::read(std::env::var("MOSS_CAPTION_FIXTURE")?)?)?;
    // The separate, full-width caption at y=200 calibrates physical pixels under Windows DPI scaling.
    data.header = format!(
        r#"<!doctype html><meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'"><style>{style}</style><div id="root"><div class="app-shell"><div class="app-body">{}</div></div></div><div style="position:absolute;top:200px;left:0;width:100%;height:8px;app-region:drag"></div>"#,
        data.header
    );
    Ok(data)
}

#[test]
#[ignore = "requires WebView2 and MOSS_CAPTION_FIXTURE exported by the desktop UI smoke test"]
fn caption_hit_test() -> anyhow::Result<()> {
    let Fixture {
        header: html,
        drag: [left, right, height],
        buttons,
    } = fixture()?;
    anyhow::ensure!(
        right - left >= 48 && buttons.len() == 12,
        "invalid header geometry"
    );
    let profile = tempfile::Builder::new()
        .prefix("moss-webview-test-")
        .tempdir()?;
    let folder = HSTRING::from(profile.path().as_os_str());
    // SAFETY: isolated STA with a never-shown host and an unattached composition
    // controller. All COM objects and callbacks stay on this thread.
    let result = unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let host = CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            w!("STATIC"),
            w!(""),
            WS_POPUP,
            0,
            0,
            900,
            640,
            None,
            None,
            None,
            None,
        )?;
        let result = (|| -> anyhow::Result<()> {
            let (tx, rx) = mpsc::channel();
            CreateCoreWebView2EnvironmentCompletedHandler::wait_for_async_operation(
                Box::new(move |handler| {
                    CreateCoreWebView2EnvironmentWithOptions(
                        PCWSTR::null(),
                        &folder,
                        None,
                        &handler,
                    )
                    .map_err(Into::into)
                }),
                Box::new(move |error, env| {
                    error?;
                    tx.send(env).unwrap();
                    Ok(())
                }),
            )?;
            let env = rx.recv()?.unwrap().cast::<ICoreWebView2Environment3>()?;
            let (tx, rx) = mpsc::channel();
            CreateCoreWebView2CompositionControllerCompletedHandler::wait_for_async_operation(
                Box::new(move |handler| {
                    env.CreateCoreWebView2CompositionController(host, &handler)
                        .map_err(Into::into)
                }),
                Box::new(move |error, view| {
                    error?;
                    tx.send(view).unwrap();
                    Ok(())
                }),
            )?;
            let composition = rx
                .recv()?
                .unwrap()
                .cast::<ICoreWebView2CompositionController4>()?;
            let controller = composition.cast::<ICoreWebView2Controller>()?;
            let scale = controller.cast::<ICoreWebView2Controller3>()?;
            scale.SetShouldDetectMonitorScaleChanges(false)?;
            scale.SetRasterizationScale(1.0)?;
            controller.SetBounds(RECT {
                left: 0,
                top: 0,
                right: 900,
                bottom: 640,
            })?;
            let web = controller.CoreWebView2()?;
            web.Settings()?
                .cast::<ICoreWebView2Settings9>()?
                .SetIsNonClientRegionSupportEnabled(true)?;
            web.NavigateToString(&HSTRING::from(html))?;
            let hit = |x, y| -> windows::core::Result<_> {
                let mut kind = COREWEBVIEW2_NON_CLIENT_REGION_KIND_NOWHERE;
                composition.GetNonClientRegionAtPoint(POINT { x, y }, &mut kind)?;
                Ok(kind)
            };
            let deadline = Instant::now() + Duration::from_secs(8);
            loop {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                let rects = composition
                    .QueryNonClientRegion(COREWEBVIEW2_NON_CLIENT_REGION_KIND_CAPTION)?;
                let mut count = 0;
                rects.Count(&mut count)?;
                if count > 0 || Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let rects =
                composition.QueryNonClientRegion(COREWEBVIEW2_NON_CLIENT_REGION_KIND_CAPTION)?;
            let mut count = 0;
            rects.Count(&mut count)?;
            let mut width = 0;
            for i in 0..count {
                let mut rect = RECT::default();
                rects.GetValueAtIndex(i, &mut rect)?;
                if rect.top >= 100 {
                    width = width.max(rect.right);
                }
            }
            anyhow::ensure!(width > 0, "no native caption regions");
            let px = |css: i32| (css * width + 450) / 900;
            eprintln!(
                "WebView2 viewport {width}px, checking drag area {left}..{right} and {} buttons",
                buttons.len()
            );
            for y in [2, height / 2, height - 2] {
                for x in (left..right).step_by(8) {
                    anyhow::ensure!(
                        hit(px(x), px(y))? == COREWEBVIEW2_NON_CLIENT_REGION_KIND_CAPTION,
                        "missing caption at ({x},{y})"
                    );
                }
            }
            for [x, y] in buttons {
                anyhow::ensure!(
                    hit(px(x), px(y))? != COREWEBVIEW2_NON_CLIENT_REGION_KIND_CAPTION,
                    "button intercepted at ({x},{y})"
                );
            }
            controller.Close()?;
            Ok(())
        })();
        DestroyWindow(host)?;
        CoUninitialize();
        result
    };
    // WebView2 releases its profile shortly after the last controller closes.
    for _ in 0..50 {
        std::thread::sleep(Duration::from_millis(100));
        if fs::remove_dir_all(profile.path()).is_ok() {
            break;
        }
    }
    result
}
