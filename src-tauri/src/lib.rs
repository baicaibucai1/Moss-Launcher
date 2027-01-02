mod backups;
mod commands;
mod content;
mod crash;
mod diagnosis;
mod friends;
mod guest_sessions;
mod instances;
mod java_selection;
mod library;
mod local_skins;
mod mod_batch;
mod mod_presentation;
mod mod_updates;
mod mod_wiki;
mod pack_portal;
mod performance;
mod server_accounts;
mod server_discovery;
mod server_sources;
mod system_memory;
mod tasks;

use anyhow::Context;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::sync::{
    Arc, Mutex, RwLock,
    atomic::{AtomicBool, Ordering},
};
use std::{env, path::Path, path::PathBuf};
use tauri::{
    Manager,
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
};

const LAUNCH_SESSION_FILE: &str = "launch-session.json";

struct LauncherInstanceLock {
    _file: std::fs::File,
}

#[derive(Clone)]
pub struct AppState {
    pub(crate) install_root: PathBuf,
    pub(crate) java_root: PathBuf,
    instances: Arc<RwLock<instances::InstanceManager>>,
    pub(crate) server_accounts: Arc<RwLock<launcher_core::ServerAccountStore>>,
    pub(crate) trusted_source_lock: Arc<Mutex<()>>,
    guest_sessions: Arc<guest_sessions::Sessions>,
    pub(crate) pending_source_confirmations: Arc<Mutex<Vec<server_sources::PendingConfirmation>>>,
    pub(crate) tasks: launcher_core::TaskRegistry,
    friends: Arc<friends::Friends>,
    launch: Arc<Mutex<Option<ActiveLaunch>>>,
    pending_crash: Arc<Mutex<Option<commands::ExitedPayload>>>,
    diagnosis: Arc<Mutex<Option<Arc<diagnosis::Index>>>>,
    launch_store_path: Option<PathBuf>,
    busy: Arc<AtomicBool>,
    busy_guard: Arc<Mutex<()>>,
    exit_requested: Arc<AtomicBool>,
    exit_prompt: Arc<AtomicBool>,
}

#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ActiveLaunch {
    pub(crate) pid: u32,
    pub(crate) instance_id: String,
    pub(crate) instance_name: String,
    pub(crate) started_at: u64,
    #[serde(default)]
    pub(crate) process_created_at_100ns: Option<u64>,
}

impl AppState {
    fn new(
        install_root: PathBuf,
        java_root: PathBuf,
        manager: instances::InstanceManager,
        server_accounts: launcher_core::ServerAccountStore,
    ) -> Self {
        let launch_store_path = install_root
            .parent()
            .map(|parent| parent.join(LAUNCH_SESSION_FILE));
        let state = Self {
            install_root,
            java_root,
            instances: Arc::new(RwLock::new(manager)),
            server_accounts: Arc::new(RwLock::new(server_accounts)),
            trusted_source_lock: Arc::default(),
            guest_sessions: Arc::default(),
            pending_source_confirmations: Arc::default(),
            tasks: launcher_core::TaskRegistry::default(),
            friends: Arc::default(),
            launch: Arc::new(Mutex::new(None)),
            pending_crash: Arc::default(),
            diagnosis: Arc::default(),
            launch_store_path,
            busy: Arc::new(AtomicBool::new(false)),
            busy_guard: Arc::new(Mutex::new(())),
            exit_requested: Arc::new(AtomicBool::new(false)),
            exit_prompt: Arc::new(AtomicBool::new(false)),
        };
        state.restore_launch_session();
        state
    }

    pub(crate) fn active_instance(&self) -> anyhow::Result<instances::ActiveInstance> {
        self.instances
            .read()
            .map_err(|_| anyhow::anyhow!("instance state lock is poisoned"))?
            .active()
    }

    pub(crate) fn instance_by_id(&self, id: &str) -> anyhow::Result<instances::ActiveInstance> {
        self.instances
            .read()
            .map_err(|_| anyhow::anyhow!("instance state lock is poisoned"))?
            .instance(id)
    }

    pub(crate) fn list_instances(&self) -> anyhow::Result<instances::InstanceList> {
        Ok(self
            .instances
            .read()
            .map_err(|_| anyhow::anyhow!("instance state lock is poisoned"))?
            .list())
    }

    pub(crate) fn switch_instance(&self, id: &str) -> anyhow::Result<instances::InstanceView> {
        self.instances
            .write()
            .map_err(|_| anyhow::anyhow!("instance state lock is poisoned"))?
            .switch(id)
    }

    pub(crate) fn create_instance(
        &self,
        request: &instances::CreateInstanceRequest,
    ) -> anyhow::Result<instances::InstanceView> {
        self.instances
            .write()
            .map_err(|_| anyhow::anyhow!("instance state lock is poisoned"))?
            .create(request)
    }

    pub(crate) fn create_pending_pack_install(
        &self,
        request: &instances::CreateInstanceRequest,
    ) -> anyhow::Result<instances::InstanceView> {
        self.instances
            .write()
            .map_err(|_| anyhow::anyhow!("instance state lock is poisoned"))?
            .create_pending_pack_install(request)
    }

    pub(crate) fn complete_pack_install(&self, id: &str) -> anyhow::Result<()> {
        self.instances
            .write()
            .map_err(|_| anyhow::anyhow!("instance state lock is poisoned"))?
            .complete_pack_install(id)
    }

    pub(crate) fn prepare_pack_install_commit(
        &self,
        id: &str,
        transaction: &mut launcher_core::transaction::FileTransaction,
    ) -> anyhow::Result<()> {
        self.instances
            .read()
            .map_err(|_| anyhow::anyhow!("instance state lock is poisoned"))?
            .prepare_pack_install_commit(id, transaction)
    }

    pub(crate) fn apply_server_sync_metadata(
        &self,
        id: &str,
        expected_server: &str,
        minecraft_version: Option<&str>,
        loader: Option<launcher_core::LoaderRef>,
        auto_join: Option<bool>,
    ) -> anyhow::Result<bool> {
        self.instances
            .write()
            .map_err(|_| anyhow::anyhow!("instance state lock is poisoned"))?
            .apply_server_sync_metadata(id, expected_server, minecraft_version, loader, auto_join)
    }

    pub(crate) fn update_instance_server(
        &self,
        id: &str,
        server: &str,
        auto_join: Option<bool>,
    ) -> anyhow::Result<instances::InstanceView> {
        self.instances
            .write()
            .map_err(|_| anyhow::anyhow!("instance state lock is poisoned"))?
            .update_server_for_with_auto_join(id, server, auto_join)
    }

    pub(crate) fn update_instance_isolation(
        &self,
        instance_id: &str,
        expected_isolation: launcher_core::IsolationMode,
        isolation: launcher_core::IsolationMode,
    ) -> anyhow::Result<instances::InstanceView> {
        let _busy = BusyGuard::acquire(self).context(
            "已有运行中的游戏或任务，或启动器正在退出，请等待当前操作结束后再切换隔离模式",
        )?;
        let _gate = self
            .busy_guard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut instances = self
            .instances
            .write()
            .map_err(|_| anyhow::anyhow!("实例状态锁已损坏，无法切换隔离模式"))?;
        if self.exit_requested.load(Ordering::Acquire) {
            anyhow::bail!("启动器正在退出，已取消切换实例隔离模式");
        }
        if self
            .tasks
            .list()
            .iter()
            .any(|task| !task.is_terminal() && !tasks::is_background_query(&task.kind))
        {
            anyhow::bail!("仍有任务正在进行，请等待任务结束后再切换隔离模式");
        }
        if self.active_launch()?.is_some() {
            anyhow::bail!("游戏中正在运行，请先退出游戏再切换隔离模式");
        }
        instances.update_isolation(instance_id, expected_isolation, isolation)
    }

    pub(crate) fn remove_instance(&self, id: &str, fallback_active: &str) -> anyhow::Result<()> {
        self.instances
            .write()
            .map_err(|_| anyhow::anyhow!("instance state lock is poisoned"))?
            .remove(id, fallback_active)
    }

    fn begin_exit(&self, confirmed: bool) -> bool {
        let _gate = self
            .busy_guard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let idle = !self.busy.load(Ordering::Acquire) && !self.tasks.has_active_tasks();
        if idle || confirmed {
            self.exit_requested.store(true, Ordering::Release);
            if !idle {
                self.tasks.cancel_all();
            }
        }
        idle
    }

    pub(crate) fn rename_instance(
        &self,
        id: &str,
        name: &str,
    ) -> anyhow::Result<instances::InstanceView> {
        // Keep the busy owner stable until the manifest and index are both saved.
        let _gate = self
            .busy_guard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut instances = self
            .instances
            .write()
            .map_err(|_| anyhow::anyhow!("instance state lock is poisoned"))?;
        if self.exit_requested.load(Ordering::Acquire)
            || (self.busy.load(Ordering::Acquire)
                && !self.tasks.list().iter().any(|task| {
                    task.kind == "game-install"
                        && task.phase == "assets"
                        && task.status == launcher_core::TaskStatus::Running
                }))
        {
            anyhow::bail!("已有任务正在进行，请等待当前操作结束");
        }
        instances.rename(id, name)
    }

    pub(crate) fn copy_instance(
        &self,
        id: &str,
        name: &str,
    ) -> anyhow::Result<instances::InstanceView> {
        self.instances
            .write()
            .map_err(|_| anyhow::anyhow!("instance state lock is poisoned"))?
            .copy(id, name)
    }

    pub(crate) fn active_launch(&self) -> anyhow::Result<Option<ActiveLaunch>> {
        self.launch
            .lock()
            .map_err(|_| anyhow::anyhow!("launch state lock is poisoned"))
            .map(|launch| launch.clone())
    }

    pub(crate) fn set_active_launch(&self, launch: ActiveLaunch) -> anyhow::Result<()> {
        let mut launch = launch;
        if launch.process_created_at_100ns.is_none() {
            launch.process_created_at_100ns = process_creation_time(launch.pid);
        }
        #[cfg(windows)]
        if launch.process_created_at_100ns.is_none() {
            anyhow::bail!("无法查询 Minecraft 进程创建时间，拒绝记录无法可靠验证的启动会话");
        }
        let mut current = self
            .launch
            .lock()
            .map_err(|_| anyhow::anyhow!("launch state lock is poisoned"))?;
        if current.is_some() {
            anyhow::bail!("another Minecraft process is already tracked");
        }
        self.persist_launch_session(&launch)?;
        *current = Some(launch);
        Ok(())
    }

    pub(crate) fn clear_active_launch(&self, pid: u32) -> anyhow::Result<()> {
        let cleared = {
            let mut current = self
                .launch
                .lock()
                .map_err(|_| anyhow::anyhow!("launch state lock is poisoned"))?;
            if current.as_ref().is_some_and(|launch| launch.pid == pid) {
                *current = None;
                true
            } else {
                false
            }
        };
        if cleared
            && let Some(path) = &self.launch_store_path
            && let Err(error) = fs::remove_file(path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            log::warn!(
                "could not remove launch session {}: {error}",
                path.display()
            );
        }
        Ok(())
    }

    fn restore_launch_session(&self) {
        let Some(path) = &self.launch_store_path else {
            return;
        };
        let backup = launch_session_backup_path(path);
        let (launch, restored_from_backup) = match read_launch_session(path) {
            Ok(Some(launch)) => (launch, false),
            Ok(None) => match read_launch_session(&backup) {
                Ok(Some(launch)) => {
                    log::warn!(
                        "launch session {} is missing or invalid; recovered {}",
                        path.display(),
                        backup.display()
                    );
                    (launch, true)
                }
                Ok(None) => {
                    let _ = fs::remove_file(&backup);
                    return;
                }
                Err(error) => {
                    log::warn!(
                        "could not read launch session backup {}: {error}",
                        backup.display()
                    );
                    return;
                }
            },
            Err(error) => {
                log::warn!("could not read launch session {}: {error}", path.display());
                return;
            }
        };
        if !process_is_alive(launch.pid, launch.process_created_at_100ns) {
            log::warn!(
                "launch session for PID {} is stale; removing it",
                launch.pid
            );
            let _ = fs::remove_file(path);
            let _ = fs::remove_file(&backup);
            return;
        }
        if restored_from_backup {
            if let Err(error) = self.persist_launch_session(&launch) {
                log::warn!(
                    "could not restore launch session {}: {error:#}",
                    path.display()
                );
            }
            let _ = fs::remove_file(&backup);
        } else {
            let _ = fs::remove_file(&backup);
        }
        match self.launch.lock() {
            Ok(mut current) => {
                if current.is_none() {
                    log::info!(
                        "restored Minecraft session PID {} for instance {}",
                        launch.pid,
                        launch.instance_name
                    );
                    *current = Some(launch);
                    self.busy.store(true, Ordering::SeqCst);
                }
            }
            Err(_) => log::error!("launch state lock is poisoned during session restore"),
        }
    }

    fn persist_launch_session(&self, launch: &ActiveLaunch) -> anyhow::Result<()> {
        let Some(path) = &self.launch_store_path else {
            return Ok(());
        };
        let bytes = serde_json::to_vec_pretty(launch).context("serialize launch session")?;
        atomic_write(path, &bytes)
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .with_context(|| format!("launch session path {} has no parent", path.display()))?;
    fs::create_dir_all(parent)
        .with_context(|| format!("create launch session directory {}", parent.display()))?;
    let temporary =
        path.with_extension(format!("json.tmp-{}-{}", std::process::id(), unix_nanos()));
    let backup = launch_session_backup_path(path);
    let result = (|| -> anyhow::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .with_context(|| format!("create {}", temporary.display()))?;
        file.write_all(bytes)
            .with_context(|| format!("write {}", temporary.display()))?;
        file.write_all(b"\n")
            .with_context(|| format!("write {}", temporary.display()))?;
        file.sync_all()
            .with_context(|| format!("sync {}", temporary.display()))?;
        drop(file);

        let _ = fs::remove_file(&backup);
        let existed = path.exists();
        if existed {
            fs::rename(path, &backup)
                .with_context(|| format!("move {} to {}", path.display(), backup.display()))?;
        }
        match fs::rename(&temporary, path) {
            Ok(()) => {
                let _ = fs::remove_file(&backup);
                Ok(())
            }
            Err(error) => {
                if existed && backup.exists() {
                    let _ = fs::rename(&backup, path);
                }
                Err(error)
                    .with_context(|| format!("move {} to {}", temporary.display(), path.display()))
            }
        }
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn launch_session_backup_path(path: &Path) -> PathBuf {
    path.with_extension("json.previous")
}

fn read_launch_session(path: &Path) -> anyhow::Result<Option<ActiveLaunch>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("read launch session {}", path.display()));
        }
    };
    match serde_json::from_slice::<ActiveLaunch>(&bytes) {
        Ok(launch) => Ok(Some(launch)),
        Err(error) => {
            log::warn!(
                "launch session {} is invalid: {error}; removing it",
                path.display()
            );
            let _ = fs::remove_file(path);
            Ok(None)
        }
    }
}

fn unix_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default()
}

#[cfg(windows)]
fn process_creation_time(pid: u32) -> Option<u64> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut creation = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut exit = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut kernel = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut user = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let success = GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user);
        CloseHandle(handle);
        if success == 0 {
            None
        } else {
            Some(((creation.dwHighDateTime as u64) << 32) | creation.dwLowDateTime as u64)
        }
    }
}

#[cfg(not(windows))]
fn process_creation_time(_pid: u32) -> Option<u64> {
    None
}

pub(crate) fn process_is_alive(pid: u32, expected_creation_time: Option<u64>) -> bool {
    match process_creation_time(pid) {
        Some(actual) => expected_creation_time.is_some_and(|expected| expected == actual),
        None => false,
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|app| {
            app.handle().plugin(
                tauri_plugin_log::Builder::default()
                    .level(log::LevelFilter::Info)
                    .build(),
            )?;

            let install_root = data_root(app.handle())?;
            launcher_core::safe_absolute_directory(&install_root)?;
            let launcher_instance_lock = acquire_launcher_instance_lock(&install_root)?;
            let source_path = install_root
                .parent()
                .context("missing data root")?
                .join("game-source.json");
            if let Ok(bytes) = fs::read(source_path)
                && let Ok(source) = serde_json::from_slice(&bytes)
            {
                launcher_core::game_sources::set_policy(source);
            }
            let java_root = install_root
                .parent()
                .context("install root has no parent directory")?
                .join("java");
            launcher_core::safe_absolute_directory(&java_root)?;
            let manager = instances::InstanceManager::load(
                install_root.clone(),
                instances::DEFAULT_SERVER_ADDRESS,
            )?;
            app.manage(launcher_instance_lock);
            let account_store_path = install_root
                .parent()
                .context("install root has no parent directory")?
                .join("server-accounts.json");
            let server_accounts =
                launcher_core::ServerAccountStore::load(account_store_path.clone())?;
            if manager.is_empty() {
                log::info!("launcher started with no instances");
            } else {
                let active = manager.active()?;
                log::info!(
                    "launcher started: install root {}, active instance {} ({})",
                    install_root.display(),
                    active.name,
                    active.game_root.display()
                );
            }
            log::info!("managed Java root: {}", java_root.display());
            log::info!("server account store: {}", account_store_path.display());
            app.manage(AppState::new(
                install_root,
                java_root,
                manager,
                server_accounts,
            ));
            let state = app.state::<AppState>().inner().clone();
            if let Ok(Some(launch)) = state.active_launch() {
                commands::monitor_restored_launch(
                    app.handle().clone(),
                    state,
                    launch.pid,
                    launch.started_at,
                );
            }
            if let Err(error) = setup_tray(app.handle()) {
                log::warn!("could not initialize system tray: {error}");
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let state = window.state::<AppState>();
                if state.busy.load(Ordering::Acquire) || state.tasks.has_active_tasks() {
                    request_exit(window.app_handle());
                    return;
                }
                if let Err(error) = window.hide() {
                    log::warn!("could not hide launcher window: {error}");
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            friends::start_friend_room,
            friends::friend_room,
            friends::leave_friend_room,
            friends::mods::friend_mod_plan,
            friends::mods::install_friend_mods,
            commands::get_launcher_status,
            commands::get_system_memory,
            performance::performance_overview,
            performance::change_performance,
            performance::experiment::change_distance_trial,
            commands::get_java_match,
            java_selection::list_java_runtimes,
            java_selection::select_java_runtime,
            commands::list_tasks,
            commands::get_task,
            commands::cancel_task,
            commands::get_launch_status,
            commands::latest_game_crash,
            commands::pending_game_crash,
            commands::dismiss_game_crash,
            commands::get_instances,
            commands::switch_instance,
            commands::create_instance,
            commands::update_instance_server,
            commands::update_instance_isolation,
            commands::rename_instance,
            commands::copy_instance,
            commands::delete_instance,
            library::create_game_instance,
            library::migration::preview_runtime_change,
            backups::instance_library,
            backups::level::world_info,
            backups::incremental::preview_snapshot,
            backups::manage_instance_files,
            library::install_instance,
            library::list_minecraft_versions,
            library::get_game_source,
            library::set_game_source,
            local_skins::get_local_default_skins,
            library::list_loader_versions,
            library::get_minecraft_version_java_major,
            content::search_content,
            content::content_versions,
            content::download_content,
            mod_wiki::mod_wiki_summary,
            library::list_instance_mods,
            library::analyze_instance_mods,
            diagnosis::inspect_launch_mods,
            diagnosis::preview_mod_trial,
            library::preview_mod_changes,
            mod_updates::identify_instance_mods,
            mod_updates::check_mod_updates,
            mod_updates::list_compatible_mod_versions,
            mod_updates::recommend_mod_versions,
            mod_updates::resolve_mod_installation,
            mod_updates::preview_mod_recommendation,
            library::set_instance_mod_enabled,
            library::delete_instance_mod,
            library::add_instance_mod,
            library::inspect_local_mods,
            library::import_local_mods,
            mod_batch::plan_mod_batch,
            mod_batch::install_mod_batch,
            mod_presentation::mod_project_icon,
            library::get_mod_icon,
            library::get_mod_cache_stats,
            library::clear_mod_cache,
            library::list_instance_mod_counts,
            library::search_modrinth_mods,
            library::list_modrinth_project_versions,
            library::plan_modrinth_install,
            library::install_modrinth,
            commands::get_server_status,
            commands::check_server_sync,
            commands::plan_server_sync,
            commands::apply_server_sync,
            commands::get_account_status,
            commands::get_curseforge_key_status,
            commands::set_curseforge_api_key,
            commands::clear_curseforge_api_key,
            commands::sign_in_microsoft,
            commands::refresh_microsoft_account,
            commands::sign_out_microsoft,
            commands::inspect_pack_file,
            commands::export_instance_pack,
            pack_portal::list_server_packs,
            pack_portal::download_server_pack,
            pack_portal::install_pack_instance,
            server_accounts::list_server_accounts,
            server_discovery::discover_moss_server,
            guest_sessions::guest_session,
            guest_sessions::presentation::guest_presentation,
            guest_sessions::releases::preview_guest_release,
            guest_sessions::releases::release_targets,
            server_sources::list_trusted_server_sources,
            server_sources::remember_trusted_server_source,
            server_sources::revoke_trusted_server_source,
            server_sources::preview_local_server_release,
            server_accounts::connect_server_account,
            server_accounts::enroll_server_account,
            server_accounts::rebind_server_account,
            server_accounts::refresh_server_account,
            server_accounts::rename_server_account,
            server_accounts::upload_server_account_skin,
            server_accounts::delete_server_account_skin,
            server_accounts::delete_server_account,
            server_accounts::set_active_server_account,
            server_accounts::get_server_account_skin,
            server_accounts::get_online_player_skin,
            server_accounts::get_server_homepage,
            server_accounts::get_server_announcement,
            server_accounts::get_server_account_logo,
            server_accounts::server_check_in,
            server_accounts::server_home_click,
            commands::install_java,
            commands::prepare_game,
            commands::launch_game
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| {
            if matches!(event, tauri::RunEvent::Exit) {
                let state = app.state::<AppState>();
                tauri::async_runtime::block_on(state.friends.stop(None));
            }
        });
}

fn request_exit(app: &tauri::AppHandle) {
    use tauri_plugin_dialog::{DialogExt, MessageDialogButtons};
    let state = app.state::<AppState>().inner().clone();
    if state.active_launch().is_ok_and(|launch| launch.is_some()) {
        if let Some(window) = app.get_webview_window("main") {
            let _ = window.hide();
        }
        return;
    }
    if state.exit_requested.load(Ordering::Acquire) {
        return;
    }
    if state.begin_exit(false) {
        app.exit(0);
        return;
    }
    if state.exit_prompt.swap(true, Ordering::AcqRel) {
        return;
    }
    let has_tasks = state.tasks.has_active_tasks();
    let message = if has_tasks {
        "退出将取消正在进行的任务。启动器会等待当前请求结束并完成清理，已校验的游戏文件可在重试时复用。"
    } else {
        "启动器仍在处理操作。确认后会等待操作完成并退出。"
    };
    let exit_label = if has_tasks {
        "取消任务并退出"
    } else {
        "完成后退出"
    };
    let handle = app.clone();
    app.dialog()
        .message(message)
        .title("退出 Moss 启动器")
        .buttons(MessageDialogButtons::OkCancelCustom(
            exit_label.into(),
            "继续运行".into(),
        ))
        .show(move |confirmed| {
            state.exit_prompt.store(false, Ordering::Release);
            if !confirmed {
                return;
            }
            if state.active_launch().is_ok_and(|launch| launch.is_some()) {
                state.exit_requested.store(false, Ordering::Release);
                if let Some(window) = handle.get_webview_window("main") {
                    let _ = window.hide();
                }
                return;
            }
            if state.begin_exit(true) {
                handle.exit(0);
                return;
            }
            std::thread::spawn(move || {
                while state.tasks.has_active_tasks() || state.busy.load(Ordering::Acquire) {
                    if state.active_launch().is_ok_and(|launch| launch.is_some()) {
                        state.exit_requested.store(false, Ordering::Release);
                        if let Some(window) = handle.get_webview_window("main") {
                            let _ = window.hide();
                        }
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                handle.exit(0);
            });
        });
}

fn setup_tray(app: &tauri::AppHandle) -> tauri::Result<()> {
    let show = MenuItem::with_id(app, "show", "打开 Moss 启动器", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "退出 Moss 启动器", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &quit])?;

    let mut builder = TrayIconBuilder::with_id("main")
        .tooltip("Moss 启动器")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => show_main_window(app),
            "quit" => request_exit(app),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }
            ) {
                show_main_window(tray.app_handle());
            }
        });

    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }

    builder.build(app)?;
    Ok(())
}

fn show_main_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

fn data_root(app: &tauri::AppHandle) -> anyhow::Result<PathBuf> {
    let configured = env::var_os("MOSSBRIDGE_HOME")
        .or_else(|| env::var_os("MC_LAUNCHER_HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let app_data = app.path().data_dir().unwrap_or_else(|_| PathBuf::from("."));
            resolve_default_data_root(&app_data)
        });
    std::path::absolute(configured).map_err(Into::into)
}

fn acquire_launcher_instance_lock(install_root: &Path) -> anyhow::Result<LauncherInstanceLock> {
    let state_root = install_root
        .parent()
        .context("install root has no parent directory")?
        .join(".mossbridge");
    launcher_core::safe_absolute_directory(&state_root).with_context(|| {
        format!(
            "create launcher instance lock directory {}",
            state_root.display()
        )
    })?;
    let lock_path = state_root.join("launcher.lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("open launcher instance lock {}", lock_path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(LauncherInstanceLock { _file: file }),
        Err(std::fs::TryLockError::WouldBlock) => anyhow::bail!(
            "另一个 Moss 启动器实例正在使用该数据目录：{}",
            install_root.display()
        ),
        Err(std::fs::TryLockError::Error(error)) => {
            Err(error).with_context(|| format!("lock launcher instance {}", install_root.display()))
        }
    }
}

fn resolve_default_data_root(app_data: &Path) -> PathBuf {
    let legacy_root = app_data.join("MCLauncher");
    let target_root = app_data.join("Mossbridge");
    let target = target_root.join("minecraft");
    let legacy = legacy_root.join("minecraft");

    if target.exists() || !legacy.exists() {
        return target;
    }

    // The common upgrade case can move the entire launcher state root at once:
    // minecraft/, instances.json, instances/, java/, accounts and launch session
    // stay together instead of splitting the installation across two parents.
    if !target_root.exists() {
        match fs::rename(&legacy_root, &target_root) {
            Ok(()) => {
                log::info!(
                    "migrated launcher data from {} to {}",
                    legacy_root.display(),
                    target_root.display()
                );
                return target;
            }
            Err(error) => log::warn!(
                "could not move legacy launcher root {} to {}: {error}; migrating individual entries",
                legacy_root.display(),
                target_root.display()
            ),
        }
    }

    if let Err(error) = launcher_core::safe_absolute_directory(&target_root) {
        log::warn!(
            "could not create migration destination {}: {error}; continuing with legacy data root {}",
            target_root.display(),
            legacy.display()
        );
        return legacy;
    }

    match std::fs::rename(&legacy, &target) {
        Ok(()) => {
            log::info!(
                "migrated game data from {} to {}",
                legacy.display(),
                target.display()
            );
            for name in [
                "instances",
                "instances.json",
                "java",
                "server-accounts.json",
                "launch-session.json",
                "launch-session.json.previous",
            ] {
                let source = legacy_root.join(name);
                let destination = target_root.join(name);
                if !source.exists() || destination.exists() {
                    continue;
                }
                match fs::rename(&source, &destination) {
                    Ok(()) => log::info!(
                        "migrated legacy launcher state {} to {}",
                        source.display(),
                        destination.display()
                    ),
                    Err(error) => log::warn!(
                        "could not migrate legacy launcher state {} to {}: {error}",
                        source.display(),
                        destination.display()
                    ),
                }
            }
            let _ = fs::remove_dir(&legacy_root);
            target
        }
        Err(error) => {
            log::warn!(
                "could not migrate launcher data from {} to {}: {error}; continuing with legacy data root",
                legacy.display(),
                target.display()
            );
            legacy
        }
    }
}

pub(crate) fn mark_idle(state: &AppState) {
    let _guard = state
        .busy_guard
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    state.busy.store(false, Ordering::SeqCst);
}

pub(crate) fn try_mark_busy(state: &AppState) -> bool {
    let _guard = state
        .busy_guard
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if state.exit_requested.load(Ordering::Acquire) {
        return false;
    }
    state
        .busy
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
}

pub(crate) struct BusyGuard {
    state: AppState,
}

impl BusyGuard {
    pub(crate) fn acquire(state: &AppState) -> Option<Self> {
        try_mark_busy(state).then(|| Self {
            state: state.clone(),
        })
    }
}

impl Drop for BusyGuard {
    fn drop(&mut self) {
        mark_idle(&self.state);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ActiveLaunch, AppState, acquire_launcher_instance_lock, process_creation_time,
        process_is_alive, resolve_default_data_root,
    };
    use crate::instances::{CreateInstanceRequest, DEFAULT_SERVER_ADDRESS, InstanceManager};
    use launcher_core::{InstanceJavaConfig, IsolationMode, ServerAccountStore};
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::Ordering;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temporary_app_data(label: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after the Unix epoch")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "mossbridge-{label}-{}-{unique}",
            std::process::id()
        ))
    }

    #[test]
    fn launcher_instance_lock_rejects_a_concurrent_process_and_can_be_reacquired() {
        let root = temporary_app_data("instance-lock");
        let install_root = root.join("minecraft");
        fs::create_dir_all(&install_root).expect("create install root");

        let first = acquire_launcher_instance_lock(&install_root).expect("first lock");
        let error = match acquire_launcher_instance_lock(&install_root) {
            Ok(_) => panic!("a second launcher instance must be rejected"),
            Err(error) => error,
        };
        assert!(format!("{error:#}").contains("另一个 Moss 启动器"));

        drop(first);
        let replacement =
            acquire_launcher_instance_lock(&install_root).expect("lock must be reusable");
        drop(replacement);
        fs::remove_dir_all(root).expect("remove test directory");
    }

    #[test]
    fn exit_and_busy_gate_are_synchronized() {
        let root = temporary_app_data("exit-gate");
        let install_root = root.join("minecraft");
        fs::create_dir_all(&install_root).unwrap();
        let manager = InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let accounts = ServerAccountStore::load(root.join("accounts.json")).unwrap();
        let state = AppState::new(install_root, root.join("java"), manager, accounts);
        assert!(super::try_mark_busy(&state));
        super::mark_idle(&state);
        let task = super::tasks::AppTask::begin(&state, "game-install").unwrap();
        assert!(!state.begin_exit(false));
        assert!(!task.context().cancel_requested());
        assert!(!state.begin_exit(true));
        assert!(task.context().cancel_requested());
        assert!(state.busy.load(Ordering::Acquire));
        task.cancel();
        assert!(state.begin_exit(true));
        assert!(!super::try_mark_busy(&state));
        assert!(!state.busy.load(Ordering::Acquire));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn only_asset_download_phase_allows_instance_rename() {
        let root = temporary_app_data("rename-task-gate");
        let install_root = root.join("minecraft");
        fs::create_dir_all(&install_root).unwrap();
        let manager = InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let accounts = ServerAccountStore::load(root.join("accounts.json")).unwrap();
        let state = AppState::new(install_root, root.join("java"), manager, accounts);
        let created = state
            .create_instance(&CreateInstanceRequest {
                name: "重命名目标".to_string(),
                server: "rename.example.com:25565".to_string(),
                auto_join: true,
                minecraft_version: Some("1.21.1".to_string()),
                loader: None,
                account: None,
                java: InstanceJavaConfig::default(),
                memory_mb: None,
                jvm_args: Vec::new(),
                game_args: Vec::new(),
                isolation: IsolationMode::Modded,
            })
            .unwrap();
        let id = created.id;
        let task = super::tasks::AppTask::begin(&state, "game-install").unwrap();
        for phase in ["checking", "preparing", "installing", "libraries"] {
            task.context().set_phase(phase);
            assert!(state.rename_instance(&id, "blocked").is_err());
        }
        task.context().set_phase("assets");
        assert_eq!(
            state.rename_instance(&id, "renamed").unwrap().name,
            "renamed"
        );
        assert!(state.busy.load(Ordering::Acquire));
        task.handle().cancel();
        assert!(state.rename_instance(&id, "cancelling").is_err());
        task.cancel();
        let prepare = super::tasks::AppTask::begin(&state, "prepare-game").unwrap();
        prepare.context().set_phase("assets");
        assert!(state.rename_instance(&id, "blocked").is_err());
        prepare.cancel();
        assert_eq!(state.active_instance().unwrap().name, "renamed");
        state.rename_instance(&id, "idle").unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn instance_isolation_update_rejects_busy_task_game_and_exit_states() {
        let root = temporary_app_data("isolation-task-gate");
        let install_root = root.join("minecraft");
        fs::create_dir_all(&install_root).unwrap();
        let manager = InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let accounts = ServerAccountStore::load(root.join("accounts.json")).unwrap();
        let state = AppState::new(install_root, root.join("java"), manager, accounts);
        let created = state
            .create_instance(&CreateInstanceRequest {
                name: "隔离门禁".to_string(),
                server: "isolation.example.com:25565".to_string(),
                auto_join: true,
                minecraft_version: Some("1.21.1".to_string()),
                loader: None,
                account: None,
                java: InstanceJavaConfig::default(),
                memory_mb: None,
                jvm_args: Vec::new(),
                game_args: Vec::new(),
                isolation: IsolationMode::Modded,
            })
            .unwrap();

        {
            let _busy = super::BusyGuard::acquire(&state).unwrap();
            let error = state
                .update_instance_isolation(&created.id, IsolationMode::Modded, IsolationMode::Full)
                .unwrap_err();
            assert!(format!("{error:#}").contains("任务"));
        }

        let task = super::tasks::AppTask::begin(&state, "game-install").unwrap();
        let error = state
            .update_instance_isolation(&created.id, IsolationMode::Modded, IsolationMode::Full)
            .unwrap_err();
        assert!(format!("{error:#}").contains("任务"));
        assert_eq!(
            state.active_instance().unwrap().isolation,
            IsolationMode::Modded
        );
        task.cancel();

        let pid = std::process::id();
        state
            .set_active_launch(ActiveLaunch {
                pid,
                instance_id: created.id.clone(),
                instance_name: created.name.clone(),
                started_at: 1,
                process_created_at_100ns: super::process_creation_time(pid),
            })
            .unwrap();
        let error = state
            .update_instance_isolation(&created.id, IsolationMode::Modded, IsolationMode::Full)
            .unwrap_err();
        assert!(format!("{error:#}").contains("游戏"));
        assert_eq!(
            state.active_instance().unwrap().isolation,
            IsolationMode::Modded
        );
        state.clear_active_launch(pid).unwrap();

        assert!(state.begin_exit(false));
        let error = state
            .update_instance_isolation(&created.id, IsolationMode::Modded, IsolationMode::Full)
            .unwrap_err();
        assert!(format!("{error:#}").contains("退出"));
        state.exit_requested.store(false, Ordering::Release);

        let updated = state
            .update_instance_isolation(&created.id, IsolationMode::Modded, IsolationMode::Full)
            .unwrap();
        assert_eq!(updated.isolation, IsolationMode::Full);
        assert_eq!(updated.isolation_options, vec![IsolationMode::Modded]);
        assert!(!state.busy.load(Ordering::Acquire));
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn process_liveness_requires_a_matching_creation_time() {
        let pid = std::process::id();
        let created = process_creation_time(pid).expect("query current process creation time");
        assert!(process_is_alive(pid, Some(created)));
        assert!(
            !process_is_alive(pid, None),
            "a session without a creation time must not trust a recycled PID"
        );
        assert!(!process_is_alive(pid, Some(created.wrapping_add(1))));
    }

    #[cfg(windows)]
    #[test]
    fn restores_a_live_session_from_the_previous_file_after_an_interrupted_replace() {
        let root = temporary_app_data("launch-session-previous");
        let install_root = root.join("minecraft");
        fs::create_dir_all(&install_root).expect("create install root");
        let pid = std::process::id();
        let created = process_creation_time(pid).expect("query current process creation time");
        let launch = ActiveLaunch {
            pid,
            instance_id: "default".to_string(),
            instance_name: "好友服务器".to_string(),
            started_at: 7,
            process_created_at_100ns: Some(created),
        };
        fs::write(root.join("launch-session.json"), b"{invalid").expect("write invalid session");
        fs::write(
            root.join("launch-session.json.previous"),
            serde_json::to_vec(&launch).expect("serialize launch session"),
        )
        .expect("write previous session");

        let manager = InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS)
            .expect("load instances");
        let accounts =
            ServerAccountStore::load(root.join("server-accounts.json")).expect("load accounts");
        let restored = AppState::new(install_root.clone(), root.join("java"), manager, accounts);

        assert_eq!(
            restored
                .active_launch()
                .expect("read launch state")
                .expect("previous launch session must be restored")
                .pid,
            pid
        );
        assert!(restored.busy.load(std::sync::atomic::Ordering::Acquire));
        assert!(root.join("launch-session.json").is_file());
        assert!(!root.join("launch-session.json.previous").exists());

        restored.clear_active_launch(pid).expect("clear launch");
        fs::remove_dir_all(root).expect("remove test directory");
    }

    #[test]
    fn migrates_legacy_data_root_when_target_is_absent() {
        let app_data = temporary_app_data("migration");
        let legacy = app_data.join("MCLauncher").join("minecraft");
        fs::create_dir_all(&legacy).expect("create legacy directory");
        fs::write(legacy.join("marker.txt"), b"legacy").expect("write marker");

        let resolved = resolve_default_data_root(&app_data);

        assert_eq!(resolved, app_data.join("Mossbridge").join("minecraft"));
        assert_eq!(
            fs::read(resolved.join("marker.txt")).expect("read migrated marker"),
            b"legacy"
        );
        assert!(!legacy.exists());
        fs::remove_dir_all(&app_data).expect("remove test directory");
    }

    #[test]
    fn migrates_the_whole_legacy_launcher_root_when_target_is_absent() {
        let app_data = temporary_app_data("whole-root-migration");
        let legacy_root = app_data.join("MCLauncher");
        let legacy = legacy_root.join("minecraft");
        fs::create_dir_all(&legacy).expect("create legacy minecraft");
        fs::write(legacy.join("marker.txt"), b"legacy").expect("write marker");
        fs::write(
            legacy_root.join("instances.json"),
            b"{\"version\":2,\"activeId\":\"default\",\"instances\":[]}",
        )
        .expect("write instances");
        fs::create_dir_all(legacy_root.join("instances").join("instance-1"))
            .expect("create instance");
        fs::write(
            legacy_root.join("server-accounts.json"),
            b"{\"accounts\":[]}",
        )
        .expect("write accounts");
        fs::create_dir_all(legacy_root.join("java").join("runtime")).expect("create java");

        let resolved = resolve_default_data_root(&app_data);

        assert_eq!(resolved, app_data.join("Mossbridge").join("minecraft"));
        assert!(resolved.join("marker.txt").is_file());
        assert!(app_data.join("Mossbridge").join("instances.json").is_file());
        assert!(
            app_data
                .join("Mossbridge")
                .join("instances")
                .join("instance-1")
                .is_dir()
        );
        assert!(
            app_data
                .join("Mossbridge")
                .join("server-accounts.json")
                .is_file()
        );
        assert!(
            app_data
                .join("Mossbridge")
                .join("java")
                .join("runtime")
                .is_dir()
        );
        assert!(!legacy_root.exists());
        fs::remove_dir_all(&app_data).expect("remove test directory");
    }

    #[test]
    fn migrates_missing_state_into_an_existing_target_root() {
        let app_data = temporary_app_data("partial-root-migration");
        let target_root = app_data.join("Mossbridge");
        fs::create_dir_all(&target_root).expect("create target root");
        fs::write(target_root.join("keep.txt"), b"keep").expect("write target marker");
        let legacy_root = app_data.join("MCLauncher");
        let legacy = legacy_root.join("minecraft");
        fs::create_dir_all(&legacy).expect("create legacy minecraft");
        fs::write(legacy.join("marker.txt"), b"legacy").expect("write marker");
        fs::write(
            legacy_root.join("instances.json"),
            b"{\"version\":2,\"activeId\":\"default\",\"instances\":[]}",
        )
        .expect("write instances");

        let resolved = resolve_default_data_root(&app_data);

        assert_eq!(resolved, target_root.join("minecraft"));
        assert!(resolved.join("marker.txt").is_file());
        assert!(target_root.join("instances.json").is_file());
        assert_eq!(
            fs::read(target_root.join("keep.txt")).expect("read target marker"),
            b"keep"
        );
        assert!(!legacy_root.exists());
        fs::remove_dir_all(&app_data).expect("remove test directory");
    }

    #[test]
    fn keeps_an_existing_new_data_root_and_leaves_legacy_data_alone() {
        let app_data = temporary_app_data("existing");
        let target = app_data.join("Mossbridge").join("minecraft");
        let legacy = app_data.join("MCLauncher").join("minecraft");
        fs::create_dir_all(&target).expect("create target directory");
        fs::create_dir_all(&legacy).expect("create legacy directory");

        let resolved = resolve_default_data_root(&app_data);

        assert_eq!(resolved, target);
        assert!(legacy.exists());
        fs::remove_dir_all(&app_data).expect("remove test directory");
    }

    #[test]
    fn restores_a_live_launch_session_after_restart() {
        let root = temporary_app_data("launch-session");
        let install_root = root.join("minecraft");
        fs::create_dir_all(&install_root).expect("create install root");
        let manager = InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS)
            .expect("load instances");
        let accounts =
            ServerAccountStore::load(root.join("server-accounts.json")).expect("load accounts");
        let state = AppState::new(install_root.clone(), root.join("java"), manager, accounts);
        let pid = std::process::id();
        state
            .set_active_launch(ActiveLaunch {
                pid,
                instance_id: "default".to_string(),
                instance_name: "好友服务器".to_string(),
                started_at: 1,
                process_created_at_100ns: None,
            })
            .expect("persist launch session");
        drop(state);

        let manager = InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS)
            .expect("reload instances");
        let accounts =
            ServerAccountStore::load(root.join("server-accounts.json")).expect("reload accounts");
        let restored = AppState::new(install_root, root.join("java"), manager, accounts);
        let launch = restored
            .active_launch()
            .expect("read launch state")
            .expect("live launch session must be restored");
        assert_eq!(launch.pid, pid);
        assert!(launch.process_created_at_100ns.is_some());
        assert!(
            restored.busy.load(std::sync::atomic::Ordering::Acquire),
            "restored live session must keep the launcher busy"
        );

        restored.clear_active_launch(pid).expect("clear launch");
        assert!(restored.active_launch().expect("read launch").is_none());
        fs::remove_dir_all(root).expect("remove test directory");
    }
}
