#![windows_subsystem = "windows"]
#[cfg(windows)]
mod live;

#[cfg(all(windows, feature = "desktop"))]
fn desktop() {
    tauri::Builder::default()
        .manage(live::Panel::default())
        .invoke_handler(tauri::generate_handler![
            live::connect,
            live::refresh,
            live::disconnect,
            live::snapshot
        ])
        .build(tauri::generate_context!())
        .expect("desktop unavailable")
        .run(|app, event| {
            use tauri::Manager;
            if let tauri::RunEvent::Exit = event {
                app.state::<live::Panel>().shutdown();
            }
        });
}
fn main() {
    #[cfg(windows)]
    {
        match std::env::args_os().skip(1).collect::<Vec<_>>().as_slice() {
            [flag] if flag == "--check" => std::process::exit(live::check()),
            #[cfg(feature = "desktop")]
            [] => desktop(),
            _ => std::process::exit(64),
        }
    }
}
