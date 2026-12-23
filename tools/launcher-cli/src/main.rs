mod cancel_control;
mod release_plan;

use anyhow::{Context, Result, bail};
use launcher_core::install_recovery::with_retry;
use launcher_core::runtime_install::{RuntimeTarget, install_runtime};
use launcher_core::{
    GamePaths, LaunchConfig, LoaderKind, LoaderRef, PackExportOptions, PackInstallOptions,
    TaskErrorCode, TaskFailure, TaskHandle, TaskRegistry, TaskRun, TaskSnapshot,
    apply_server_sync_with_context, authenticate_with_device_code, check_server_sync_with_manifest,
    classify_task_error, detect_java, discover_server, export_instance_mrpack_with_control, http,
    inspect_java, inspect_pack, install_temurin_jre_with_control, is_cancelled_error, launch,
    microsoft_client_id, ping_server, plan_server_sync, plan_server_sync_with_cancel,
    prepare_launch, refresh_saved_account, saved_profile, sign_out,
};
use std::collections::HashMap;
use std::env;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

const DEFAULT_VERSION: &str = "1.21.1";
const DEFAULT_ROOT: &str = ".minecraft-test";
const MINIMUM_JAVA_MAJOR: u32 = 21;
const SIGNAL_TEST_COMMAND: &str = "__signal-test";
const SIGNAL_TEST_HELPER_ENV: &str = "MOSSBRIDGE_CLI_SIGNAL_TEST_HELPER";
const SIGNAL_TEST_READY_ENV: &str = "MOSSBRIDGE_CLI_SIGNAL_TEST_READY";
const SIGNAL_TEST_CANCELLED_ENV: &str = "MOSSBRIDGE_CLI_SIGNAL_TEST_CANCELLED";

fn main() {
    let args = env::args().skip(1).collect::<Vec<_>>();
    if uses_task_runtime(&args) && !cancel_control::install() {
        eprintln!("warning: could not install the Ctrl+C handler");
    }
    let json = wants_json(&args);
    if let Err(error) = run(args) {
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&json_error_payload(&error))
                    .expect("serialize CLI error payload")
            );
        } else {
            eprintln!("error: {error:#}");
        }
        std::process::exit(exit_code_for_error(&error));
    }
}

fn uses_task_runtime(args: &[String]) -> bool {
    matches!(
        (
            args.first().map(String::as_str),
            args.get(1).map(String::as_str)
        ),
        (None, _)
            | (Some(SIGNAL_TEST_COMMAND), _)
            | (Some("install"), _)
            | (Some("launch"), _)
            | (Some("run"), _)
            | (Some("java"), Some("install"))
            | (Some("server"), Some("update"))
            | (Some("loader"), Some("install"))
            | (Some("pack"), Some("install"))
            | (Some("pack"), Some("export"))
    )
}

fn exit_code_for_error(error: &anyhow::Error) -> i32 {
    let code = task_snapshot_failure(error)
        .map(|failure| failure.code)
        .unwrap_or_else(|| classify_task_error(error));
    exit_code_for_task_code(code, cancel_control::signal_number())
}

fn exit_code_for_task_code(code: TaskErrorCode, signal: Option<u32>) -> i32 {
    if code == TaskErrorCode::Cancelled {
        cancel_control::cancelled_exit_code(signal)
    } else {
        1
    }
}

fn report_task_start(task: &TaskHandle, json: bool) {
    if !json {
        let snapshot = task.snapshot();
        eprintln!("task {}: {}", snapshot.id, snapshot.kind);
    }
}

fn wants_json(args: &[String]) -> bool {
    let json_command = matches!(
        (
            args.first().map(String::as_str),
            args.get(1).map(String::as_str)
        ),
        (Some(SIGNAL_TEST_COMMAND), _)
            | (Some("install"), _)
            | (Some("java"), Some("install"))
            | (Some("server"), Some("update"))
            | (Some("loader"), Some("install"))
            | (Some("pack"), Some("install"))
            | (Some("pack"), Some("export"))
            | (Some("pack"), Some("inspect"))
            | (Some("server"), Some("discover"))
            | (Some("server"), Some("release-plan"))
            | (Some("server"), Some("status"))
            | (Some("server"), Some("sync"))
    );
    if !json_command {
        return false;
    }

    let mut json = false;
    for argument in args {
        if argument == "--json" {
            json = true;
        } else if let Some(value) = argument.strip_prefix("--json=") {
            json = parse_boolean_flag("json", value).unwrap_or(true);
        }
    }
    json
}

#[derive(Debug)]
struct TaskSnapshotFailure {
    code: TaskErrorCode,
    message: String,
    snapshot: TaskSnapshot,
}

impl std::fmt::Display for TaskSnapshotFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for TaskSnapshotFailure {}

fn with_task_snapshot(error: anyhow::Error, snapshot: TaskSnapshot) -> anyhow::Error {
    let code = classify_task_error(&error);
    let message = format!("{error:#}");
    anyhow::Error::new(TaskSnapshotFailure {
        code,
        message,
        snapshot,
    })
}

fn task_snapshot_failure(error: &anyhow::Error) -> Option<&TaskSnapshotFailure> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<TaskSnapshotFailure>())
}

fn json_error_payload(error: &anyhow::Error) -> serde_json::Value {
    let failure = task_snapshot_failure(error);
    let code = failure
        .map(|failure| failure.code)
        .unwrap_or_else(|| classify_task_error(error));
    let mut payload = serde_json::json!({
        "ok": false,
        "error": {
            "code": code.as_str(),
            "message": format!("{error:#}"),
        }
    });
    if let Some(failure) = failure {
        payload["task"] =
            serde_json::to_value(&failure.snapshot).unwrap_or(serde_json::Value::Null);
    }
    payload
}

fn print_json(value: &serde_json::Value) -> Result<()> {
    println!(
        "{}",
        serde_json::to_string_pretty(value).context("serialize JSON output")?
    );
    Ok(())
}

fn task_success_payload(task: TaskSnapshot, result: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "ok": true,
        "task": task,
        "result": result,
    })
}

fn validate_flags(command: &str, flags: &HashMap<String, String>, allowed: &[&str]) -> Result<()> {
    for key in flags.keys() {
        if !allowed.contains(&key.as_str()) {
            bail!("unknown flag for {command}: --{key}");
        }
    }
    Ok(())
}

fn cancellation_message() -> String {
    match cancel_control::signal_number() {
        Some(2) => "cancelled by Ctrl+C".to_string(),
        Some(15) => "cancelled by SIGTERM".to_string(),
        Some(21) => "cancelled by Ctrl+Break".to_string(),
        Some(signal) => format!("cancelled by signal {signal}"),
        None => "task cancelled".to_string(),
    }
}

fn signal_cancellation_error(original: Option<&anyhow::Error>) -> anyhow::Error {
    let message = match original {
        Some(error) => format!("{}: {error:#}", cancellation_message()),
        None => cancellation_message(),
    };
    anyhow::Error::new(TaskFailure::new(TaskErrorCode::Cancelled, message))
}

fn apply_signal_cancellation<T>(result: Result<T>) -> Result<T> {
    if !cancel_control::interrupted() {
        return result;
    }
    match result {
        Err(error) if is_cancelled_error(&error) => Err(error),
        Ok(_) => Err(signal_cancellation_error(None)),
        Err(error) => Err(signal_cancellation_error(Some(&error))),
    }
}

fn settle_task<T>(run: TaskRun, task: TaskHandle, result: Result<T>) -> Result<(T, TaskSnapshot)> {
    let result = apply_signal_cancellation(result);
    match result {
        Ok(value) => {
            run.complete();
            Ok((value, task.snapshot()))
        }
        Err(error) if is_cancelled_error(&error) => {
            run.cancelled();
            Err(with_task_snapshot(error, task.snapshot()))
        }
        Err(error) => {
            run.fail(classify_task_error(&error), format!("{error:#}"));
            Err(with_task_snapshot(error, task.snapshot()))
        }
    }
}

fn run(mut args: Vec<String>) -> Result<()> {
    let command = if args.is_empty() {
        "run".to_string()
    } else {
        args.remove(0)
    };

    match command.as_str() {
        SIGNAL_TEST_COMMAND => signal_test_command(&args),
        "auth" => auth_command(&args),
        "doctor" => doctor(&args),
        "install" => install(&args),
        "java" => java_command(&args),
        "loader" => loader_command(&args),
        "launch" => launch_command(&args),
        "pack" => pack_command(&args),
        "server" => server_command(&args),
        "run" => run_command(&args),
        "help" | "--help" | "-h" => {
            print_help();
            Ok(())
        }
        other => bail!("unknown command: {other} (use --help)"),
    }
}

fn signal_test_command(args: &[String]) -> Result<()> {
    if env::var_os(SIGNAL_TEST_HELPER_ENV).as_deref() != Some(std::ffi::OsStr::new("1")) {
        bail!("unknown command: {SIGNAL_TEST_COMMAND} (use --help)");
    }

    hide_signal_test_console();
    let flags = parse_flags(args)?;
    validate_flags(SIGNAL_TEST_COMMAND, &flags, &["json", "stall"])?;
    let json = flag_enabled(&flags, "json")?;
    let stall = flag_enabled(&flags, "stall")?;
    let registry = TaskRegistry::new(8);
    let run = registry.start("signal-test");
    let task = run.task().clone();
    report_task_start(&task, json);
    let context = run.context();
    context.set_phase("waiting");
    let cancel = context.cancel_token();
    let _cancellation = cancel_control::register(&cancel);
    eprintln!("signal-test: task started");
    write_signal_test_marker(SIGNAL_TEST_READY_ENV)?;

    let deadline = Instant::now() + Duration::from_secs(30);
    while !cancel.is_cancelled() {
        if Instant::now() >= deadline {
            bail!("signal-test timed out waiting for cancellation");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    context.set_phase("cancelling");
    eprintln!("signal-test: cancellation observed");
    write_signal_test_marker(SIGNAL_TEST_CANCELLED_ENV)?;

    if stall {
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        bail!("signal-test did not receive a second signal");
    }

    let error = anyhow::Error::new(TaskFailure::new(
        TaskErrorCode::Cancelled,
        "signal-test cancelled",
    ));
    settle_task::<()>(run, task, Err(error)).map(|_| ())
}

fn write_signal_test_marker(variable: &str) -> Result<()> {
    let Some(path) = env::var_os(variable) else {
        return Ok(());
    };
    std::fs::write(&path, b"ready")
        .with_context(|| format!("write signal-test marker {}", PathBuf::from(path).display()))
}

#[cfg(windows)]
fn hide_signal_test_console() {
    use windows_sys::Win32::System::Console::GetConsoleWindow;
    use windows_sys::Win32::UI::WindowsAndMessaging::{SW_HIDE, ShowWindow};

    unsafe {
        let window = GetConsoleWindow();
        if !window.is_null() {
            let _ = ShowWindow(window, SW_HIDE);
        }
    }
}

#[cfg(not(windows))]
fn hide_signal_test_console() {}

fn auth_command(args: &[String]) -> Result<()> {
    let Some(subcommand) = args.first() else {
        bail!("missing auth subcommand (use `auth login`)");
    };
    match subcommand.as_str() {
        "login" => auth_login(&args[1..]),
        "status" => auth_status(&args[1..]),
        "refresh" => auth_refresh(&args[1..]),
        "logout" => auth_logout(&args[1..]),
        other => bail!("unknown auth subcommand: {other}"),
    }
}

fn auth_login(args: &[String]) -> Result<()> {
    let flags = parse_flags(args)?;
    validate_flags("auth login", &flags, &["client-id"])?;
    let client_id = microsoft_client_id(flags.get("client-id").map(String::as_str))?;
    let client = http::client()?;
    let account = authenticate_with_device_code(&client, &client_id, |prompt| {
        eprintln!("{}", prompt.message);
        if let Some(uri) = &prompt.verification_uri_complete {
            eprintln!("可直接打开：{uri}");
        } else {
            eprintln!("请打开：{}", prompt.verification_uri);
            eprintln!("并输入代码：{}", prompt.user_code);
        }
        eprintln!("设备码将在 {} 秒后过期", prompt.expires_in);
    })?;
    account.save()?;
    let profile = account.profile();
    println!("Signed in as {} ({})", profile.name, profile.id);
    Ok(())
}

fn auth_status(args: &[String]) -> Result<()> {
    let flags = parse_flags(args)?;
    validate_flags("auth status", &flags, &[])?;
    match saved_profile()? {
        Some(profile) => println!("Signed in as {} ({})", profile.name, profile.id),
        None => println!("No saved account"),
    }
    Ok(())
}

fn auth_refresh(args: &[String]) -> Result<()> {
    let flags = parse_flags(args)?;
    validate_flags("auth refresh", &flags, &["client-id"])?;
    let client_id = microsoft_client_id(flags.get("client-id").map(String::as_str))?;
    let client = http::client()?;
    let account = refresh_saved_account(&client, &client_id)?;
    let profile = account.profile();
    println!("Refreshed {} ({})", profile.name, profile.id);
    Ok(())
}

fn auth_logout(args: &[String]) -> Result<()> {
    let flags = parse_flags(args)?;
    validate_flags("auth logout", &flags, &[])?;
    sign_out()?;
    println!("Signed out");
    Ok(())
}

fn loader_command(args: &[String]) -> Result<()> {
    let Some(subcommand) = args.first() else {
        bail!("missing loader subcommand (use `loader install`)");
    };
    match subcommand.as_str() {
        "install" => loader_install(&args[1..]),
        other => bail!("unknown loader subcommand: {other}"),
    }
}

fn loader_install(args: &[String]) -> Result<()> {
    let flags = parse_flags(args)?;
    validate_flags(
        "loader install",
        &flags,
        &[
            "json",
            "loader",
            "minecraft",
            "loader-version",
            "root",
            "java",
        ],
    )?;
    let json = flag_enabled(&flags, "json")?;
    let kind = flag(&flags, "loader", "neoforge");
    let kind = parse_loader_kind(&kind)?;
    let minecraft = flag(&flags, "minecraft", DEFAULT_VERSION);
    let loader = if kind == LoaderKind::Vanilla {
        None
    } else {
        Some(LoaderRef {
            kind,
            version: flags
                .get("loader-version")
                .context("missing --loader-version for loader install")?
                .clone(),
        })
    };
    let root = PathBuf::from(flag(&flags, "root", DEFAULT_ROOT));
    let paths = GamePaths::new(root.clone());
    let client = http::client()?;
    let java = if matches!(kind, LoaderKind::Forge | LoaderKind::NeoForge) {
        Some(find_java(flags.get("java").map(String::as_str), &root)?)
    } else {
        None
    };
    let registry = TaskRegistry::new(8);
    let run = registry.start("loader-install");
    let task = run.task().clone();
    report_task_start(&task, json);
    let context = run.context();
    context.set_phase("checking");
    let cancel = context.cancel_token();
    let _cancellation = cancel_control::register(&cancel);
    let result = with_retry(
        &cancel,
        || {
            install_runtime(
                &client,
                &paths,
                RuntimeTarget::Official {
                    game: minecraft.clone(),
                    loader: loader.clone(),
                    java: java.clone(),
                },
                &context,
                |event| eprintln!("{}", event.message),
            )
        },
        |reason| {
            context.set_phase("retrying");
            eprintln!("{reason}");
        },
    );
    if result.is_ok() {
        context.set_phase("completed");
    }
    let (result, snapshot) = settle_task(run, task, result)?;
    if json {
        print_json(&task_success_payload(
            snapshot,
            serde_json::json!({
                "loaderId": result.loader_id,
                "minecraft": minecraft,
                "classpathEntries": result.version.classpath.len(),
                "reused": result.reused,
                "installerSha256": result.installer_sha256,
            }),
        ))?;
        return Ok(());
    }
    println!(
        "Installed {} (minecraft {}, {} classpath entries, reused={})",
        result.loader_id,
        minecraft,
        result.version.classpath.len(),
        result.reused
    );
    if let Some(hash) = result.installer_sha256 {
        println!("installer sha256: {hash}");
    }
    Ok(())
}

fn java_command(args: &[String]) -> Result<()> {
    let Some(subcommand) = args.first() else {
        bail!("missing java subcommand (use `java install`)");
    };
    match subcommand.as_str() {
        "install" => java_install(&args[1..]),
        other => bail!("unknown java subcommand: {other}"),
    }
}

fn java_install(args: &[String]) -> Result<()> {
    let flags = parse_flags(args)?;
    validate_flags("java install", &flags, &["json", "root"])?;
    let json = flag_enabled(&flags, "json")?;
    let root = PathBuf::from(flag(&flags, "root", DEFAULT_ROOT));
    let registry = TaskRegistry::new(8);
    let run = registry.start("java-install");
    let task = run.task().clone();
    report_task_start(&task, json);
    let context = run.context();
    context.set_phase("metadata");
    context.set_steps(0, 2);
    let mut last_percent = u64::MAX;
    let cancel = context.cancel_token();
    let _cancellation = cancel_control::register(&cancel);
    let result = install_temurin_jre_with_control(
        &root,
        MINIMUM_JAVA_MAJOR,
        &cancel,
        |downloaded, total| {
            context.set_phase("downloading");
            context.set_steps(1, 2);
            context.set_bytes(downloaded, total);
            let percent = downloaded
                .saturating_mul(100)
                .checked_div(total)
                .unwrap_or(0);
            if percent != last_percent {
                last_percent = percent;
                eprintln!(
                    "downloading Java 21: {percent}% ({} / {} MiB)",
                    downloaded / (1024 * 1024),
                    total / (1024 * 1024)
                );
            }
        },
    );
    if result.is_ok() {
        context.set_phase("completed");
        context.set_steps(2, 2);
    }
    let (runtime, snapshot) = settle_task(run, task, result)?;
    if json {
        print_json(&task_success_payload(
            snapshot,
            serde_json::json!({
                "version": runtime.version,
                "major": runtime.major,
                "path": runtime.path.to_string_lossy(),
            }),
        ))?;
    } else {
        println!(
            "Installed Java {} at {}",
            runtime.version,
            runtime.path.display()
        );
    }
    Ok(())
}

fn pack_command(args: &[String]) -> Result<()> {
    let Some(subcommand) = args.first() else {
        bail!("missing pack subcommand (use `pack inspect <file.mrpack>`)");
    };

    match subcommand.as_str() {
        "inspect" => pack_inspect(&args[1..]),
        "install" => pack_install(&args[1..]),
        "export" => pack_export(&args[1..]),
        other => bail!("unknown pack subcommand: {other}"),
    }
}

fn pack_inspect(args: &[String]) -> Result<()> {
    let (path, flags) = match args {
        [path, remaining @ ..] if !path.starts_with("--") => {
            let flags = parse_flags(remaining)?;
            validate_flags("pack inspect", &flags, &["json"])?;
            (PathBuf::from(path), flags)
        }
        _ => {
            let flags = parse_flags(args)?;
            validate_flags("pack inspect", &flags, &["path", "json"])?;
            let path = flags
                .get("path")
                .context("missing --path value for pack inspect")?;
            (PathBuf::from(path), flags)
        }
    };
    let _ = flag_enabled(&flags, "json")?;

    let descriptor = inspect_pack(&path)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&descriptor).context("serialize pack descriptor")?
    );
    Ok(())
}

fn pack_install(args: &[String]) -> Result<()> {
    let (path, flags) = match args {
        [path, remaining @ ..] if !path.starts_with("--") => {
            let flags = parse_flags(remaining)?;
            validate_flags(
                "pack install",
                &flags,
                &["json", "root", "curseforge-api-key", "owner-id"],
            )?;
            (PathBuf::from(path), flags)
        }
        _ => {
            let flags = parse_flags(args)?;
            validate_flags(
                "pack install",
                &flags,
                &["path", "json", "root", "curseforge-api-key", "owner-id"],
            )?;
            let path = flags
                .get("path")
                .context("missing pack path (use `pack install <file> --root <dir>`)")?;
            (PathBuf::from(path), flags)
        }
    };
    let json = flag_enabled(&flags, "json")?;
    let root = PathBuf::from(flag(&flags, "root", DEFAULT_ROOT));
    let options = PackInstallOptions {
        curseforge_api_key: flags.get("curseforge-api-key").cloned(),
        seed_bundled_worlds: !root.try_exists()?,
        owner_id: flags.get("owner-id").cloned(),
        ..PackInstallOptions::default()
    };
    let registry = TaskRegistry::new(8);
    let run = registry.start("pack-install");
    let task = run.task().clone();
    report_task_start(&task, json);
    let context = run.context();
    context.set_phase("preparing");
    let cancel = context.cancel_token();
    let _cancellation = cancel_control::register(&cancel);
    let result = launcher_core::packs::install_pack_planned(
        &path,
        &root,
        &options,
        &context,
        |_| Ok(()),
        |progress| {
            eprintln!(
                "installing {}/{}: {}",
                progress.current, progress.total, progress.path
            );
        },
    );
    if result.is_ok() {
        context.set_phase("completed");
    }
    let (report, snapshot) = settle_task(run, task, result)?;
    if json {
        print_json(&task_success_payload(
            snapshot,
            serde_json::to_value(report).context("serialize pack install report")?,
        ))?;
        return Ok(());
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&report).context("serialize pack install report")?
    );
    Ok(())
}

fn pack_export(args: &[String]) -> Result<()> {
    let flags = parse_flags(args)?;
    validate_flags(
        "pack export",
        &flags,
        &[
            "json",
            "no-auto-join",
            "include-user-files",
            "root",
            "output",
            "name",
            "version",
            "minecraft",
            "loader",
            "loader-version",
            "server",
            "server-name",
        ],
    )?;
    let json = flag_enabled(&flags, "json")?;
    let no_auto_join = flag_enabled(&flags, "no-auto-join")?;
    let include_user_files = flag_enabled(&flags, "include-user-files")?;
    let root = PathBuf::from(flag(&flags, "root", DEFAULT_ROOT));
    let output = PathBuf::from(
        flags
            .get("output")
            .context("missing --output for pack export")?,
    );
    let name = flag(&flags, "name", "Moss 实例");
    let version = flag(&flags, "version", "1.0.0");
    let game_version = flag(&flags, "minecraft", DEFAULT_VERSION);
    let loader_kind = parse_loader_kind(&flag(&flags, "loader", "vanilla"))?;
    let loader = if loader_kind == LoaderKind::Vanilla {
        None
    } else {
        Some(LoaderRef {
            kind: loader_kind,
            version: flags
                .get("loader-version")
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .context("missing --loader-version for pack export")?,
        })
    };
    let options = PackExportOptions {
        name,
        version,
        game_version,
        loader,
        server: flags.get("server").cloned(),
        server_name: flags.get("server-name").cloned(),
        auto_join: !no_auto_join,
        include_user_files,
    };
    let registry = TaskRegistry::new(8);
    let run = registry.start("pack-export");
    let task = run.task().clone();
    report_task_start(&task, json);
    let context = run.context();
    context.set_phase("preparing");
    let cancel = context.cancel_token();
    let _cancellation = cancel_control::register(&cancel);
    let result = export_instance_mrpack_with_control(
        &root,
        &output,
        &options,
        |progress| {
            context.set_phase("preparing");
            context.set_steps(progress.current as u64, progress.total as u64);
            eprintln!(
                "exporting {}/{}: {}",
                progress.current, progress.total, progress.path
            );
        },
        &cancel,
    );
    if result.is_ok() {
        context.set_phase("completed");
    }
    let (report, snapshot) = settle_task(run, task, result)?;
    if json {
        print_json(&task_success_payload(
            snapshot,
            serde_json::to_value(report).context("serialize pack export report")?,
        ))?;
        return Ok(());
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&report).context("serialize pack export report")?
    );
    Ok(())
}

fn parse_loader_kind(value: &str) -> Result<LoaderKind> {
    match value.trim().to_ascii_lowercase().as_str() {
        "vanilla" => Ok(LoaderKind::Vanilla),
        "fabric" => Ok(LoaderKind::Fabric),
        "quilt" => Ok(LoaderKind::Quilt),
        "forge" => Ok(LoaderKind::Forge),
        "neoforge" | "neo-forge" => Ok(LoaderKind::NeoForge),
        other => bail!("unsupported loader: {other}"),
    }
}

fn server_command(args: &[String]) -> Result<()> {
    let Some(subcommand) = args.first() else {
        bail!("missing server subcommand (use `server status <host:port>`)");
    };

    match subcommand.as_str() {
        "discover" => server_discover(&args[1..]),
        "release-plan" => release_plan::run(&args[1..]),
        "status" => server_status(&args[1..]),
        "sync" => server_sync_command(&args[1..]),
        "update" => server_update_command(&args[1..]),
        other => bail!("unknown server subcommand: {other}"),
    }
}

fn server_discover(args: &[String]) -> Result<()> {
    let usage = "usage: server discover <origin> [--expect-server-id <uuid>] [--json]";
    let (origin, remaining) = args
        .split_first()
        .filter(|(origin, _)| !origin.starts_with("--"))
        .context(usage)?;
    // Invalid positional values and flags can include private URLs. Keep them out of errors.
    let flags = parse_flags(remaining).map_err(|_| anyhow::anyhow!(usage))?;
    validate_flags("server discover", &flags, &["expect-server-id", "json"])
        .map_err(|_| anyhow::anyhow!(usage))?;
    if remaining
        .iter()
        .filter(|arg| *arg == "--expect-server-id" || arg.starts_with("--expect-server-id="))
        .count()
        > 1
    {
        bail!("specify --expect-server-id only once");
    }
    let json = flag_enabled(&flags, "json").map_err(|_| anyhow::anyhow!(usage))?;
    let descriptor = discover_server(origin, flags.get("expect-server-id").map(String::as_str))?;
    if json {
        return print_json(&serde_json::json!({ "ok": true, "result": descriptor }));
    }
    println!(
        "{} (Moss v{})",
        descriptor.name, descriptor.protocol_version
    );
    println!("Server ID: {}", descriptor.server_id);
    println!("Minecraft: {}", descriptor.game_address);
    if !descriptor.capabilities.is_empty() {
        println!("Capabilities: {}", descriptor.capabilities.join(", "));
    }
    if let Some(admission) = descriptor.admission {
        println!(
            "Admission: offline={:?}, official={:?}",
            admission.offline, admission.official
        );
    }
    Ok(())
}

fn server_status(args: &[String]) -> Result<()> {
    let (address, flags) = match args {
        [address, remaining @ ..] if !address.starts_with("--") => {
            let flags = parse_flags(remaining)?;
            validate_flags("server status", &flags, &["json"])?;
            (address.clone(), flags)
        }
        _ => {
            let flags = parse_flags(args)?;
            validate_flags("server status", &flags, &["address", "json"])?;
            let address = flags
                .get("address")
                .context("missing --address value for server status")?
                .clone();
            (address, flags)
        }
    };
    let _ = flag_enabled(&flags, "json")?;
    let status = ping_server(&address)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&status).context("serialize server status")?
    );
    Ok(())
}

fn server_sync_command(args: &[String]) -> Result<()> {
    let (address, remaining) = match args {
        [address, remaining @ ..] if !address.starts_with("--") => (address.clone(), remaining),
        _ => {
            let flags = parse_flags(args)?;
            validate_flags(
                "server sync",
                &flags,
                &["address", "root", "manifest", "json"],
            )?;
            let address = flags
                .get("address")
                .context("missing --address value for server sync")?
                .clone();
            print_server_sync(&address, &flags)?;
            return Ok(());
        }
    };

    let flags = parse_flags(remaining)?;
    validate_flags("server sync", &flags, &["root", "manifest", "json"])?;
    print_server_sync(&address, &flags)
}

fn print_server_sync(address: &str, flags: &HashMap<String, String>) -> Result<()> {
    let root = PathBuf::from(flag(flags, "root", DEFAULT_ROOT));
    eprintln!("server sync target root: {}", root.display());
    let status =
        check_server_sync_with_manifest(address, &root, flags.get("manifest").map(String::as_str))?;
    let plan = plan_server_sync(address, &root, flags.get("manifest").map(String::as_str))?;
    if !flag_enabled(flags, "json")? {
        eprintln!(
            "server sync plan: add {}, change {}, delete {}, protected {}, conflicts {}, extra {}, download {} bytes",
            plan.additions,
            plan.changes,
            plan.deletions,
            plan.protected_files,
            plan.conflict_files,
            plan.extra_files,
            plan.download_bytes
        );
    }
    let mut output = serde_json::to_value(status).context("serialize server sync status")?;
    output["updatePlan"] = serde_json::to_value(plan)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&output).context("serialize server sync status")?
    );
    Ok(())
}

fn server_update_command(args: &[String]) -> Result<()> {
    let (address, remaining) = match args {
        [address, remaining @ ..] if !address.starts_with("--") => (address.clone(), remaining),
        _ => {
            let flags = parse_flags(args)?;
            validate_flags(
                "server update",
                &flags,
                &["address", "root", "manifest", "json"],
            )?;
            let address = flags
                .get("address")
                .context("missing --address value for server update")?
                .clone();
            return print_server_update(&address, &flags);
        }
    };

    let flags = parse_flags(remaining)?;
    validate_flags("server update", &flags, &["root", "manifest", "json"])?;
    print_server_update(&address, &flags)
}

fn print_server_update(address: &str, flags: &HashMap<String, String>) -> Result<()> {
    let json = flag_enabled(flags, "json")?;
    let root = PathBuf::from(flag(flags, "root", DEFAULT_ROOT));
    eprintln!(
        "server sync target root: {} (updates/deletions will be planned against this directory)",
        root.display()
    );
    let registry = TaskRegistry::new(8);
    let run = registry.start("server-sync");
    let task = run.task().clone();
    report_task_start(&task, json);
    let context = run.context();
    let _cancellation = cancel_control::register(&context.cancel_token());
    context.set_phase("planning");
    let plan = match plan_server_sync_with_cancel(
        address,
        &root,
        flags.get("manifest").map(String::as_str),
        &context.cancel_token(),
    ) {
        Ok(plan) if plan.supported => plan,
        Ok(_) => {
            let error = anyhow::anyhow!("server does not advertise a Moss update manifest");
            settle_task(run, task, Err::<(), _>(error))?;
            unreachable!("settle_task must return an error for a failed plan");
        }
        Err(error) => {
            settle_task(run, task, Err::<(), _>(error))?;
            unreachable!("settle_task must return an error for a failed plan");
        }
    };
    if !json {
        eprintln!(
            "server sync plan for {}: add {}, change {}, delete {}, protected {}, conflicts {}, extra {}, download {} bytes",
            plan.game_root,
            plan.additions,
            plan.changes,
            plan.deletions,
            plan.protected_files,
            plan.conflict_files,
            plan.extra_files,
            plan.download_bytes
        );
        for operation in plan.operations.iter().take(100) {
            eprintln!("  {:?}: {}", operation.change, operation.relative_path);
        }
        if plan.operations.len() > 100 {
            eprintln!(
                "  ... and {} more planned operations",
                plan.operations.len() - 100
            );
        }
    }
    context.set_phase("downloading");
    let result = apply_server_sync_with_context(
        address,
        &root,
        flags.get("manifest").map(String::as_str),
        &context,
        |progress| {
            eprintln!(
                "server sync {}/{}: {}",
                progress.current, progress.total, progress.path
            );
        },
    );
    let (applied, snapshot) = settle_task(run, task, result)?;
    if json {
        let mut payload =
            serde_json::to_value(applied).context("serialize server update result")?;
        payload["targetRoot"] = serde_json::json!(plan.game_root);
        payload["plan"] = serde_json::to_value(plan)?;
        print_json(&task_success_payload(snapshot, payload))?;
    } else {
        println!(
            "{}",
            serde_json::to_string_pretty(&applied).context("serialize server update result")?
        );
    }
    Ok(())
}

fn install(args: &[String]) -> Result<()> {
    let flags = parse_flags(args)?;
    validate_flags("install", &flags, &["version", "root", "json"])?;
    let json = flag_enabled(&flags, "json")?;
    let version = flag(&flags, "version", DEFAULT_VERSION);
    let root = PathBuf::from(flag(&flags, "root", DEFAULT_ROOT));
    let paths = GamePaths::new(root.clone());
    let client = http::client()?;
    let registry = TaskRegistry::new(8);
    let run = registry.start("version-install");
    let task = run.task().clone();
    report_task_start(&task, json);
    let context = run.context();
    context.set_phase("downloading metadata");
    let cancel = context.cancel_token();
    let _cancellation = cancel_control::register(&cancel);
    let result = with_retry(
        &cancel,
        || {
            install_runtime(
                &client,
                &paths,
                RuntimeTarget::vanilla(&version),
                &context,
                |_| {},
            )
            .map(|r| r.version)
        },
        |reason| {
            context.set_phase("retrying");
            eprintln!("{reason}");
        },
    );
    if result.is_ok() {
        context.set_phase("completed");
    }
    let (installed, snapshot) = settle_task(run, task, result)?;
    if json {
        print_json(&task_success_payload(
            snapshot,
            serde_json::json!({
                "id": installed.id,
                "root": paths.display_root().display().to_string(),
                "classpathEntries": installed.classpath.len(),
            }),
        ))?;
    } else {
        println!(
            "Installed {} at {} ({} classpath entries)",
            installed.id,
            paths.display_root().display(),
            installed.classpath.len()
        );
    }
    Ok(())
}

fn launch_command(args: &[String]) -> Result<()> {
    let flags = parse_flags(args)?;
    validate_flags(
        "launch",
        &flags,
        &[
            "online",
            "dry-run",
            "version",
            "root",
            "username",
            "java",
            "memory",
            "width",
            "height",
            "game-dir",
            "server",
            "client-id",
            "uuid",
        ],
    )?;
    let online = flag_enabled(&flags, "online")?;
    let dry_run = flag_enabled(&flags, "dry-run")?;
    let version = flag(&flags, "version", DEFAULT_VERSION);
    let root = PathBuf::from(flag(&flags, "root", DEFAULT_ROOT));
    let paths = GamePaths::new(root.clone());
    let mut username = flag(&flags, "username", "Player");
    let java = find_java(flags.get("java").map(String::as_str), &root)?;
    let memory_mb = flag(&flags, "memory", "2048")
        .parse::<u32>()
        .context("--memory must be a number")?;
    let width = flag(&flags, "width", "854")
        .parse::<u32>()
        .context("--width must be a number")?;
    let height = flag(&flags, "height", "480")
        .parse::<u32>()
        .context("--height must be a number")?;
    let game_dir = flags
        .get("game-dir")
        .map(PathBuf::from)
        .unwrap_or_else(|| paths.display_root().to_path_buf());
    let server = flags.get("server").cloned();

    let client = http::client()?;
    let auth = if online {
        let client_id = microsoft_client_id(flags.get("client-id").map(String::as_str))?;
        let account = refresh_saved_account(&client, &client_id)?;
        username = account.session().username().to_string();
        Some(account.session().clone())
    } else {
        None
    };
    let registry = TaskRegistry::new(8);
    let run = registry.start("version-launch");
    let task = run.task().clone();
    report_task_start(&task, false);
    let context = run.context();
    context.set_phase("preparing version");
    let cancel = context.cancel_token();
    let _cancellation = cancel_control::register(&cancel);
    let target = if paths.version_json(&version).is_file() {
        RuntimeTarget::Local(version.clone())
    } else {
        RuntimeTarget::vanilla(&version)
    };
    let installed_result =
        install_runtime(&client, &paths, target, &context, |_| {}).map(|r| r.version);
    if installed_result.is_ok() {
        context.set_phase("completed");
    }
    let (installed, _) = settle_task(run, task, installed_result)?;

    let config = LaunchConfig {
        java,
        username,
        uuid: flags.get("uuid").cloned(),
        memory_mb,
        width,
        height,
        game_dir,
        server,
        auth,
        environment: Vec::new(),
        extra_jvm_args: Vec::new(),
        extra_game_args: Vec::new(),
    };

    if dry_run {
        let plan = prepare_launch(&installed, &paths, &config)?;
        println!("java={}", plan.java.display());
        for argument in &plan.jvm_args {
            println!("jvm={argument}");
        }
        println!("main={}", plan.main_class);
        for argument in &plan.game_args {
            println!("game={argument}");
        }
        return Ok(());
    }

    let mut child = launch(&installed, &paths, &config)?;
    let status = loop {
        if cancel.is_cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(anyhow::Error::new(TaskFailure::new(
                TaskErrorCode::Cancelled,
                "Minecraft launch cancelled",
            )));
        }
        if let Some(status) = child.try_wait().context("wait for Minecraft process")? {
            break status;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    println!("Minecraft exited with {status}");
    if !status.success() {
        bail!("Minecraft exited with {status}");
    }
    Ok(())
}

fn run_command(args: &[String]) -> Result<()> {
    launch_command(args)
}

fn doctor(args: &[String]) -> Result<()> {
    let flags = parse_flags(args)?;
    validate_flags("doctor", &flags, &["java", "root"])?;
    let root = PathBuf::from(flag(&flags, "root", DEFAULT_ROOT));
    let java = find_java(flags.get("java").map(String::as_str), &root)?;

    println!("java: {}", java.display());
    let output = Command::new(&java)
        .arg("-version")
        .output()
        .with_context(|| format!("run {}", java.display()))?;
    print!("{}", String::from_utf8_lossy(&output.stderr));
    println!("root: {}", root.display());
    println!("default version: {DEFAULT_VERSION}");
    match http::configured_proxy_display() {
        Some(proxy) => println!("proxy: {proxy}"),
        None => println!("proxy: none"),
    }
    Ok(())
}

fn find_java(explicit: Option<&str>, root: &std::path::Path) -> Result<PathBuf> {
    if let Some(path) = explicit {
        let path = PathBuf::from(path);
        if !path.is_file() {
            bail!("--java path does not exist: {}", path.display());
        }
        let runtime =
            inspect_java(&path).with_context(|| format!("inspect Java at {}", path.display()))?;
        if runtime.major < MINIMUM_JAVA_MAJOR {
            bail!(
                "Java {} is too old; Minecraft 1.21.1 requires Java {MINIMUM_JAVA_MAJOR}+",
                runtime.major
            );
        }
        return Ok(runtime.path);
    }

    detect_java(
        &{
            let mut roots = launcher_core::java::managed_java_search_roots(root);
            roots.push(PathBuf::from(".tools"));
            roots
        },
        MINIMUM_JAVA_MAJOR,
    )
    .map(|runtime| runtime.path)
    .map_err(|error| error.context("Java not found; pass --java <path-to-java.exe>"))
}

fn parse_flags(args: &[String]) -> Result<HashMap<String, String>> {
    const BOOLEAN_FLAGS: &[&str] = &[
        "json",
        "dry-run",
        "online",
        "no-auto-join",
        "include-user-files",
        "stall",
    ];

    let mut flags = HashMap::new();
    let mut index = 0;
    while index < args.len() {
        let argument = &args[index];
        let Some(key) = argument.strip_prefix("--") else {
            bail!("unexpected argument: {argument}");
        };
        if let Some((key, value)) = key.split_once('=') {
            if key.is_empty() {
                bail!("invalid flag: {argument}");
            }
            flags.insert(key.to_string(), value.to_string());
            index += 1;
            continue;
        }
        index += 1;
        if BOOLEAN_FLAGS.contains(&key) {
            flags.insert(key.to_string(), "true".to_string());
            continue;
        }
        let Some(value) = args.get(index).filter(|value| !value.starts_with("--")) else {
            bail!("flag --{key} requires a value");
        };
        flags.insert(key.to_string(), value.clone());
        index += 1;
    }
    Ok(flags)
}

fn parse_boolean_flag(key: &str, value: &str) -> Result<bool> {
    match value {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => bail!("invalid boolean value for --{key}: {value:?} (expected true or false)"),
    }
}

fn flag_enabled(flags: &HashMap<String, String>, key: &str) -> Result<bool> {
    match flags.get(key) {
        Some(value) => parse_boolean_flag(key, value),
        None => Ok(false),
    }
}

fn flag(flags: &HashMap<String, String>, key: &str, default: &str) -> String {
    flags
        .get(key)
        .cloned()
        .unwrap_or_else(|| default.to_string())
}

fn print_help() {
    println!(
        r#"mossbridge-cli

Commands:
  auth login [--client-id <azure-app-id>]
  auth status
  auth refresh [--client-id <azure-app-id>]
  auth logout
  doctor   [--java <path>] [--root <dir>]
  install  [--version 1.21.1] [--root <dir>] [--json]
  loader install --loader <vanilla|fabric|quilt|forge|neoforge> --loader-version <version>
           [--minecraft 1.21.1] [--root <dir>] [--java <path>] [--json]
  java install [--root <dir>] [--json]
  launch   [--version 1.21.1] [--root <dir>] [--java <path>]
           [--username <name>] [--memory <mb>] [--width <px>] [--height <px>]
           [--server <host:port>] [--game-dir <dir>] [--online]
           [--client-id <azure-app-id>] [--dry-run]
  pack inspect <file.mrpack|zip>
  pack install <file.mrpack|zip> [--root <dir>] [--curseforge-api-key <key>] [--owner-id <stable-id>] [--json]
  pack export [--root <dir>] --output <file.mrpack> [--name <name>] [--version <ver>]
              [--minecraft 1.21.1] [--loader <kind>] [--loader-version <ver>]
              [--include-user-files] [--json]
  server discover <origin> [--expect-server-id <uuid>] [--json]
           e.g. https://example.com (HTTP only for loopback)
  server release-plan --manifest <local-file> --root <game-dir>
           --expect-server-id <uuid> --channel <channel> --revision <sha256>
           [--json]
  server status <host:port>
  server sync <host:port> [--root <dir>] [--manifest <url>]
  server update <host:port> [--root <dir>] [--manifest <url>] [--json]
  run      same as launch

Defaults:
  version: 1.21.1
  root:    .minecraft-test
  java:    MOSSBRIDGE_JAVA, JAVA_HOME, managed runtime, Windows registry,
           common install directories, PATH
  auth:    --client-id or MOSSBRIDGE_MS_CLIENT_ID
  JSON:    add --json to install, java install, server update, loader install, or pack commands
           ({{"ok":true,"task":{{...}},"result":{{...}}}}); errors use a stable error code
"#
    );
}

#[cfg(test)]
mod tests {
    use super::{
        SIGNAL_TEST_COMMAND, exit_code_for_error, exit_code_for_task_code, flag_enabled,
        json_error_payload, parse_flags, parse_loader_kind, run, uses_task_runtime, validate_flags,
        wants_json, with_task_snapshot,
    };
    use launcher_core::{TaskErrorCode, TaskFailure, TaskRegistry};

    #[test]
    fn parses_flags_and_boolean_switches() {
        let flags = parse_flags(&[
            "--root".to_string(),
            ".minecraft-test".to_string(),
            "--json".to_string(),
            "--dry-run".to_string(),
        ])
        .unwrap();

        assert_eq!(
            flags.get("root").map(String::as_str),
            Some(".minecraft-test")
        );
        assert!(flag_enabled(&flags, "dry-run").unwrap());
        assert!(flag_enabled(&flags, "json").unwrap());
    }

    #[test]
    fn explicit_false_boolean_flags_are_disabled() {
        let flags = parse_flags(&[
            "--json=false".to_string(),
            "--dry-run=false".to_string(),
            "--online=false".to_string(),
            "--no-auto-join=false".to_string(),
            "--include-user-files=false".to_string(),
        ])
        .unwrap();

        assert!(!flag_enabled(&flags, "json").unwrap());
        assert!(!flag_enabled(&flags, "dry-run").unwrap());
        assert!(!flag_enabled(&flags, "online").unwrap());
        assert!(!flag_enabled(&flags, "no-auto-join").unwrap());
        assert!(!flag_enabled(&flags, "include-user-files").unwrap());
        assert!(!flag_enabled(&flags, "missing").unwrap());
    }

    #[test]
    fn invalid_boolean_values_are_rejected() {
        let flags = parse_flags(&["--json=maybe".to_string(), "--dry-run=1".to_string()]).unwrap();

        let error = flag_enabled(&flags, "json").unwrap_err();
        assert!(error.to_string().contains("--json"));
        assert!(error.to_string().contains("expected true or false"));

        let error = flag_enabled(&flags, "dry-run").unwrap_err();
        assert!(error.to_string().contains("--dry-run"));
    }

    #[test]
    fn inspection_and_status_commands_reject_invalid_json_values() {
        let inspect = run(vec![
            "pack".to_string(),
            "inspect".to_string(),
            "missing.mrpack".to_string(),
            "--json=maybe".to_string(),
        ])
        .unwrap_err();
        assert!(inspect.to_string().contains("--json"));

        let status = run(vec![
            "server".to_string(),
            "status".to_string(),
            "--address=127.0.0.1:1".to_string(),
            "--json=maybe".to_string(),
        ])
        .unwrap_err();
        assert!(status.to_string().contains("--json"));
    }

    #[test]
    fn rejects_value_flags_without_a_value() {
        let error = parse_flags(&["--root".to_string(), "--json".to_string()]).unwrap_err();
        assert!(error.to_string().contains("requires a value"));
    }

    #[test]
    fn boolean_flags_do_not_swallow_positional_arguments() {
        let error = parse_flags(&["--json".to_string(), "unexpected".to_string()]).unwrap_err();
        assert!(error.to_string().contains("unexpected argument"));

        let flags = parse_flags(&["--root=game".to_string(), "--json".to_string()]).unwrap();
        assert_eq!(flags.get("root").map(String::as_str), Some("game"));
        assert_eq!(flags.get("json").map(String::as_str), Some("true"));
    }

    #[test]
    fn rejects_positional_arguments_in_flag_parser() {
        let error = parse_flags(&["hhost:25565".to_string()]).unwrap_err();
        assert!(error.to_string().contains("unexpected argument"));
    }

    #[test]
    fn rejects_flags_that_a_command_does_not_consume() {
        let flags = parse_flags(&[
            "--json".to_string(),
            "--dry-run".to_string(),
            "--root=.".to_string(),
        ])
        .unwrap();

        let error = validate_flags("java install", &flags, &["json", "root"]).unwrap_err();
        assert!(error.to_string().contains("--dry-run"));

        let flags = parse_flags(&["--root".to_string(), ".".to_string()]).unwrap();
        validate_flags("java install", &flags, &["json", "root"]).unwrap();
    }

    #[test]
    fn parses_loader_aliases_case_insensitively() {
        assert_eq!(
            parse_loader_kind("NeoForge").unwrap(),
            launcher_core::LoaderKind::NeoForge
        );
        assert_eq!(
            parse_loader_kind("neo-forge").unwrap(),
            launcher_core::LoaderKind::NeoForge
        );
        assert!(parse_loader_kind("unknown").is_err());
    }

    #[test]
    fn json_error_payload_uses_stable_task_error_codes() {
        let error = anyhow::Error::new(TaskFailure::new(
            TaskErrorCode::HashMismatch,
            "download digest mismatch",
        ));
        let payload = json_error_payload(&error);

        assert_eq!(payload["ok"], false);
        assert_eq!(payload["error"]["code"], "hash_mismatch");
        assert!(
            payload["error"]["message"]
                .as_str()
                .unwrap()
                .contains("digest mismatch")
        );
    }

    #[test]
    fn json_mode_covers_task_and_json_commands() {
        assert!(wants_json(&["install".to_string(), "--json".to_string()]));
        assert!(wants_json(&[
            "java".to_string(),
            "install".to_string(),
            "--json".to_string()
        ]));
        assert!(wants_json(&[
            "server".to_string(),
            "update".to_string(),
            "--json".to_string()
        ]));
        assert!(wants_json(&[
            "loader".to_string(),
            "install".to_string(),
            "--json".to_string()
        ]));
        assert!(wants_json(&[
            "pack".to_string(),
            "install".to_string(),
            "--json".to_string()
        ]));
        assert!(wants_json(&[
            "pack".to_string(),
            "export".to_string(),
            "--json".to_string()
        ]));
        assert!(wants_json(&[
            "pack".to_string(),
            "install".to_string(),
            "--json=true".to_string()
        ]));
        assert!(wants_json(&[
            "pack".to_string(),
            "inspect".to_string(),
            "pack.mrpack".to_string(),
            "--json".to_string()
        ]));
        assert!(wants_json(&[
            "server".to_string(),
            "status".to_string(),
            "localhost:25565".to_string(),
            "--json".to_string()
        ]));
        assert!(wants_json(&[
            "server".to_string(),
            "sync".to_string(),
            "localhost:25565".to_string(),
            "--json".to_string()
        ]));
        assert!(!wants_json(&["doctor".to_string(), "--json".to_string()]));
    }

    #[test]
    fn top_level_json_mode_matches_strict_flag_values() {
        for args in [
            vec!["java", "install", "--json=false"],
            vec!["server", "update", "localhost:25565", "--json=false"],
            vec!["loader", "install", "--json=false"],
            vec!["pack", "install", "pack.mrpack", "--json=false"],
            vec!["pack", "export", "--json=false"],
            vec!["pack", "inspect", "pack.mrpack", "--json=false"],
            vec!["server", "status", "localhost:25565", "--json=false"],
            vec!["server", "sync", "localhost:25565", "--json=false"],
        ] {
            assert!(!wants_json(
                &args.into_iter().map(str::to_string).collect::<Vec<_>>()
            ));
        }

        assert!(wants_json(&[
            "java".to_string(),
            "install".to_string(),
            "--json=maybe".to_string(),
        ]));
        assert!(!wants_json(&[
            "java".to_string(),
            "install".to_string(),
            "--json=true".to_string(),
            "--json=false".to_string(),
        ]));
        assert!(wants_json(&[
            "java".to_string(),
            "install".to_string(),
            "--json=false".to_string(),
            "--json=true".to_string(),
        ]));
    }

    #[test]
    fn cancelled_errors_use_signal_specific_exit_codes() {
        let error = anyhow::Error::new(TaskFailure::new(
            TaskErrorCode::Cancelled,
            "cancelled by Ctrl+C",
        ));

        assert_eq!(
            exit_code_for_task_code(TaskErrorCode::Cancelled, Some(2)),
            130
        );
        assert_eq!(
            exit_code_for_task_code(TaskErrorCode::Cancelled, Some(15)),
            143
        );
        assert_eq!(
            exit_code_for_task_code(TaskErrorCode::Cancelled, Some(21)),
            149
        );
        assert_eq!(exit_code_for_task_code(TaskErrorCode::Cancelled, None), 130);
        assert_eq!(json_error_payload(&error)["error"]["code"], "cancelled");
    }

    #[test]
    fn ordinary_errors_use_exit_code_1() {
        let error = anyhow::anyhow!("network unavailable");

        assert_eq!(exit_code_for_error(&error), 1);
    }

    #[test]
    fn task_errors_carry_the_terminal_snapshot() {
        let registry = TaskRegistry::new(8);
        let run = registry.start("cli-test");
        let task = run.task().clone();
        run.cancelled();
        let snapshot = task.snapshot();
        let error = with_task_snapshot(
            anyhow::Error::new(TaskFailure::new(
                TaskErrorCode::Cancelled,
                "cancelled by Ctrl+C",
            )),
            snapshot.clone(),
        );

        let payload = json_error_payload(&error);

        assert_eq!(payload["ok"], false);
        assert_eq!(payload["error"]["code"], "cancelled");
        assert_eq!(payload["task"]["id"], serde_json::json!(snapshot.id));
        assert_eq!(payload["task"]["status"], "cancelled");
        assert_eq!(
            exit_code_for_task_code(TaskErrorCode::Cancelled, Some(2)),
            130
        );
    }

    #[test]
    fn task_runtime_classification_covers_every_command_path() {
        assert!(uses_task_runtime(&[]));
        for args in [
            &[SIGNAL_TEST_COMMAND][..],
            &["install"],
            &["launch"],
            &["run"],
            &["java", "install"],
            &["server", "update"],
            &["loader", "install"],
            &["pack", "install"],
            &["pack", "export"],
        ] {
            assert!(
                uses_task_runtime(&args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>()),
                "{args:?} should use the task runtime"
            );
        }

        for args in [
            &["auth"][..],
            &["auth", "login"][..],
            &["auth", "status"],
            &["auth", "refresh"],
            &["auth", "logout"],
            &["doctor"],
            &["java"],
            &["java", "unknown"],
            &["loader"],
            &["loader", "unknown"],
            &["pack"],
            &["pack", "inspect"],
            &["pack", "unknown"],
            &["server"],
            &["server", "discover"],
            &["server", "status"],
            &["server", "sync"],
            &["server", "unknown"],
            &["help"],
            &["--help"],
            &["-h"],
            &["unknown-command"],
        ] {
            assert!(
                !uses_task_runtime(&args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>()),
                "{args:?} must not install the task signal handler"
            );
        }
    }
}
