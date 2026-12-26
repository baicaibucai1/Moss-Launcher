#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod monitor;

use std::sync::Mutex;
use tauri::Manager;
use tokio::sync::oneshot;

// Local provisioning can offer a first profile without embedding an operator's
// host in the installer. The UI still requires an explicit save and connect.
#[tauri::command]
fn initial_profile(app: tauri::AppHandle) -> Option<String> {
    let path = app
        .path()
        .app_config_dir()
        .ok()?
        .join("initial-server.json");
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > 4096 {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

#[derive(Default)]
struct Active(Mutex<Option<(u32, oneshot::Sender<()>)>>);

#[tauri::command]
async fn sample(
    target: monitor::Target,
    request: u32,
    state: tauri::State<'_, Active>,
) -> Result<monitor::Sample, String> {
    let (tx, rx) = oneshot::channel();
    {
        let mut active = state.0.lock().unwrap();
        if active.is_some() {
            return Err("上一次采样尚未结束，请稍后再试。".into());
        }
        *active = Some((request, tx));
    }
    let result = tokio::select! {
        _ = rx => Err("采样已取消。".into()),
        result = monitor::sample(&target) => result,
    };
    let mut active = state.0.lock().unwrap();
    if active.as_ref().is_some_and(|(id, _)| *id == request) {
        active.take();
    }
    result
}

#[tauri::command]
fn cancel_sample(request: u32, state: tauri::State<'_, Active>) {
    let mut active = state.0.lock().unwrap();
    if active.as_ref().is_some_and(|(id, _)| *id == request) {
        active.take();
    }
}

#[tauri::command]
async fn console(
    target: monitor::Target,
    service: String,
) -> Result<monitor::ConsoleOutput, String> {
    monitor::console(&target, &service).await
}

#[tauri::command]
async fn service_action(
    target: monitor::Target,
    service: String,
    operation: String,
) -> Result<(), String> {
    monitor::action(&target, &service, &operation).await
}

#[tauri::command]
async fn send_game_command(
    target: monitor::Target,
    password: String,
    command: String,
) -> Result<String, String> {
    monitor::send_rcon(&target, &password, &command).await
}

fn main() {
    tauri::Builder::default()
        .manage(Active::default())
        .invoke_handler(tauri::generate_handler![
            sample,
            cancel_sample,
            initial_profile,
            console,
            service_action,
            send_game_command
        ])
        .run(tauri::generate_context!())
        .expect("无法启动 Moss Service");
}
