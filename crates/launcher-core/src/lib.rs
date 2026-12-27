pub mod arguments;
pub mod auth;
pub mod curseforge;
pub mod curseforge_key;
pub mod diagnostic_preview;
pub mod download;
pub mod game_options;
pub mod game_sources;
pub mod http;
pub mod install_recovery;
pub mod instance;
pub mod integrity;
pub mod java;
pub mod java_install;
pub mod launch;
pub mod loader;
pub mod loader_catalog;
pub mod mod_cache;
pub mod mod_compatibility;
pub mod mod_dependencies;
pub mod mod_icons;
pub mod mod_import;
pub mod mod_metadata;
pub mod mod_recommendation;
pub mod mod_updates;

#[cfg(test)]
mod mod_test_support;
pub mod modrinth;
pub mod mods;
pub mod ownership;
pub mod packs;
pub mod paths;
pub mod plan;
mod process;
pub mod runtime_install;
pub mod server_account;
pub mod server_discovery;
pub mod server_release;
pub use mossbridge_protocol::server_status;
pub mod server_sync;
pub mod task;
pub mod transaction;
pub mod version;
pub mod version_catalog;
pub mod visual_pack;

pub use curseforge_key::{
    CURSEFORGE_API_KEY_ENV, clear_curseforge_api_key, configured_curseforge_api_key,
    save_curseforge_api_key,
};
pub use download::{
    DownloadAttemptReport, DownloadError, DownloadFailureKind, DownloadFailureReport, DownloadItem,
    DownloadProgress, DownloadReport, DownloadResourceKind, DownloadSource, DownloadSourceKind,
    DownloadStatus, classify_task_error, download, hash_file_sha256,
};
pub use game_options::{
    DEFAULT_GAME_LANGUAGE, DEFAULT_MASTER_VOLUME, DEFAULT_MOUSE_SENSITIVITY, GameOptions,
    SUPPORTED_GAME_LANGUAGES, configure_game_options, normalize_game_language,
};
pub use instance::{
    INSTANCE_MANIFEST_DIR, INSTANCE_MANIFEST_FILE, INSTANCE_MANIFEST_RELATIVE_PATH,
    INSTANCE_MANIFEST_SCHEMA_VERSION, InstanceJavaConfig, InstanceManifest, IsolationMode,
    backup_corrupt_instance_manifest, instance_manifest_exists, instance_manifest_path,
    instance_manifest_schema_version, read_instance_manifest, validate_id as validate_instance_id,
    write_instance_manifest,
};
pub use integrity::{
    INTEGRITY_CACHE_DIR, INTEGRITY_CACHE_FILE, INTEGRITY_CACHE_SCHEMA_VERSION, IntegrityCache,
    IntegrityCheck, IntegrityLevel, IntegrityMode, IntegrityRecord,
};
pub use java::{
    JavaRuntime, detect_java, find_java, find_managed_java, inspect_java,
    legacy_managed_runtime_home, managed_java_search_roots, managed_runtime_home,
    managed_runtime_root,
};
pub use java_install::{install_temurin_jre, install_temurin_jre_with_control};
pub use launch::{LaunchConfig, PreparedLaunch, launch, offline_uuid, prepare_launch};
pub use loader::{
    LoaderInstallProgress, LoaderInstallResult, install_forge, install_loader,
    install_loader_with_control, install_neoforge,
};
pub use ownership::{
    DEFAULT_PROTECTED_PREFIXES, DesiredManagedFile, FileProtection, MANAGED_FILES_DIR,
    MANAGED_FILES_FILE, MANAGED_FILES_RELATIVE_PATH, MANAGED_FILES_SCHEMA_VERSION, ManagedFileLoad,
    ManagedFileRecord, ManagedFileStore, UpdateChange, UpdateOptions, UpdatePlan, UpdatePlanEntry,
    build_update_plan, is_sha256,
};
pub use packs::{
    FileSide, LoaderKind, LoaderRef, PackContent, PackDescriptor, PackExportOptions,
    PackExportReport, PackFile, PackFormat, PackInstallOptions, PackInstallProgress,
    PackInstallReport, PackOverride, PackPackage, export_instance_mrpack,
    export_instance_mrpack_with_control, inspect_pack, install_pack, install_pack_with_options,
    install_pack_with_options_controlled, install_pack_with_options_controlled_with_commit,
};
pub use paths::{
    GamePaths, ensure_managed_path_allowed, is_link_or_reparse, is_reserved_instance_path,
    safe_absolute_directory, safe_destination, safe_directory,
};
pub use plan::{
    InstallPlan, InstallPlanSnapshot, InstallStep, InstallStepKind, PlanError, PlanFailure,
    StepContext, StepProgress, StepSnapshot, StepStatus,
};
pub use server_account::{
    ServerAccountRecord, ServerAccountStore, clear_server_account_token,
    clear_server_cli_access_key, delete_account_skin, download_account_skin, enroll_account,
    fetch_account_config, fetch_current_account, load_server_account_token,
    load_server_cli_access_key, normalize_cli_url, parse_skin_model, rebind_account,
    rename_account, save_server_account_token, save_server_cli_access_key, upload_account_skin,
    validate_skin_bytes, verify_account_session,
};
pub use server_discovery::{discover_server, normalize_discovery_origin};
pub use server_status::{ServerStatus, parse_server_address, ping_server};
pub use server_sync::{
    ServerSyncApplied, ServerSyncOperation, ServerSyncPlan, ServerSyncProgress, ServerSyncStatus,
    apply_server_sync, apply_server_sync_with_context, check_server_sync,
    check_server_sync_with_manifest, plan_server_sync, plan_server_sync_with_cancel,
};
pub use task::{
    CancelToken, TaskContext, TaskError, TaskErrorCode, TaskFailure, TaskHandle, TaskId,
    TaskRegistry, TaskRun, TaskSnapshot, TaskStatus, is_cancelled_error, task_error_code,
    task_failure,
};
pub use version::{
    GAME_INSTALL_STATE_RELATIVE_PATH, GameInstallStatus, InstalledVersion, LocalVersionState,
    VERSION_COMPLETE_MARKER, begin_game_install, fail_game_install, finish_game_install,
    install_version, install_version_with_control, interrupt_game_install,
    local_version_installation_state, local_version_installation_state_in, mark_version_complete,
    prepare_local_version, prepare_local_version_with_control, read_game_install_status,
};

pub const LAUNCHER_NAME: &str = "mossbridge";
pub const LAUNCHER_VERSION: &str = env!("CARGO_PKG_VERSION");
pub use auth::{
    AuthSession, AuthenticatedAccount, DeviceCodePrompt, MICROSOFT_CLIENT_ID_ENV, MinecraftProfile,
    authenticate_with_device_code, microsoft_client_id, refresh_saved_account, saved_profile,
    sign_out,
};
