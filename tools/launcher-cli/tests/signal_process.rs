#[cfg(not(windows))]
fn main() {
    println!("SKIP signal_process: Windows console control tests only");
}

#[cfg(windows)]
fn main() {
    std::process::exit(windows_signal_process::main());
}

#[cfg(windows)]
mod windows_signal_process {
    use serde_json::Value;
    use std::io::Read;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
    use std::{env, os::windows::process::CommandExt, process, thread};
    use windows_sys::Win32::System::Console::{
        AttachConsole, CTRL_BREAK_EVENT, CTRL_C_EVENT, FreeConsole, GenerateConsoleCtrlEvent,
        SetConsoleCtrlHandler,
    };
    use windows_sys::Win32::System::Threading::{CREATE_NEW_CONSOLE, CREATE_NEW_PROCESS_GROUP};

    const SENDER_MODE: &str = "--send-console-event";
    const SENDER_SKIP_CODE: i32 = 77;
    const SIGNAL_TEST_COMMAND: &str = "__signal-test";
    const SIGNAL_TEST_HELPER_ENV: &str = "MOSSBRIDGE_CLI_SIGNAL_TEST_HELPER";
    const SIGNAL_TEST_READY_ENV: &str = "MOSSBRIDGE_CLI_SIGNAL_TEST_READY";
    const SIGNAL_TEST_CANCELLED_ENV: &str = "MOSSBRIDGE_CLI_SIGNAL_TEST_CANCELLED";

    enum CaseOutcome {
        Passed,
        Skipped(String),
        Failed(String),
    }

    type TestCase = (&'static str, fn() -> CaseOutcome);

    struct Captured {
        status: ExitStatus,
        stdout: String,
        stderr: String,
    }

    struct Target {
        child: Child,
        stdout: Option<JoinHandle<Vec<u8>>>,
        stderr: Option<JoinHandle<Vec<u8>>>,
    }

    struct TempPaths {
        ready: PathBuf,
        cancelled: PathBuf,
    }

    impl TempPaths {
        fn new(label: &str) -> Self {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let prefix = format!("mossbridge-signal-{}-{label}-{nonce}", process::id());
            let directory = env::temp_dir();
            Self {
                ready: directory.join(format!("{prefix}-ready")),
                cancelled: directory.join(format!("{prefix}-cancelled")),
            }
        }

        fn cleanup(&self) {
            let _ = std::fs::remove_file(&self.ready);
            let _ = std::fs::remove_file(&self.cancelled);
        }
    }

    impl Target {
        fn spawn(stall: bool, paths: &TempPaths) -> Result<Self, String> {
            let mut command = Command::new(env!("CARGO_BIN_EXE_launcher-cli"));
            command
                .arg(SIGNAL_TEST_COMMAND)
                .arg("--json")
                .env(SIGNAL_TEST_HELPER_ENV, "1")
                .env(SIGNAL_TEST_READY_ENV, &paths.ready)
                .env(SIGNAL_TEST_CANCELLED_ENV, &paths.cancelled)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .creation_flags(CREATE_NEW_CONSOLE | CREATE_NEW_PROCESS_GROUP);
            if stall {
                command.arg("--stall");
            }

            let mut child = command
                .spawn()
                .map_err(|error| format!("launch signal-test target: {error}"))?;
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| "capture target stdout".to_string())?;
            let stderr = child
                .stderr
                .take()
                .ok_or_else(|| "capture target stderr".to_string())?;
            Ok(Self {
                child,
                stdout: Some(thread::spawn(move || read_pipe(stdout))),
                stderr: Some(thread::spawn(move || read_pipe(stderr))),
            })
        }

        fn pid(&self) -> u32 {
            self.child.id()
        }

        fn wait_for_marker(&mut self, path: &Path, timeout: Duration) -> Result<(), String> {
            let deadline = Instant::now() + timeout;
            loop {
                if path.is_file() {
                    return Ok(());
                }
                if let Some(status) = self
                    .child
                    .try_wait()
                    .map_err(|error| format!("poll signal-test target: {error}"))?
                {
                    let captured = self.capture(status);
                    return Err(format!(
                        "target exited before marker {} appeared\n{}",
                        path.display(),
                        captured.summary()
                    ));
                }
                if Instant::now() >= deadline {
                    return Err(format!(
                        "timed out waiting for target marker {}",
                        path.display()
                    ));
                }
                thread::sleep(Duration::from_millis(20));
            }
        }

        fn ensure_running(&mut self) -> Result<(), String> {
            if let Some(status) = self
                .child
                .try_wait()
                .map_err(|error| format!("poll signal-test target: {error}"))?
            {
                let captured = self.capture(status);
                return Err(format!(
                    "target exited before the second signal\n{}",
                    captured.summary()
                ));
            }
            Ok(())
        }

        fn wait_for_exit(&mut self, timeout: Duration) -> Result<Captured, String> {
            let deadline = Instant::now() + timeout;
            loop {
                if let Some(status) = self
                    .child
                    .try_wait()
                    .map_err(|error| format!("poll signal-test target: {error}"))?
                {
                    return Ok(self.capture(status));
                }
                if Instant::now() >= deadline {
                    let _ = self.child.kill();
                    let status = self
                        .child
                        .wait()
                        .map_err(|error| format!("reap signal-test target: {error}"))?;
                    let captured = self.capture(status);
                    return Err(format!(
                        "timed out waiting for signal-test target exit\n{}",
                        captured.summary()
                    ));
                }
                thread::sleep(Duration::from_millis(20));
            }
        }

        fn capture(&mut self, status: ExitStatus) -> Captured {
            let stdout = self
                .stdout
                .take()
                .map(|handle| handle.join().unwrap_or_default())
                .unwrap_or_default();
            let stderr = self
                .stderr
                .take()
                .map(|handle| handle.join().unwrap_or_default())
                .unwrap_or_default();
            Captured {
                status,
                stdout: String::from_utf8_lossy(&stdout).into_owned(),
                stderr: String::from_utf8_lossy(&stderr).into_owned(),
            }
        }
    }

    impl Drop for Target {
        fn drop(&mut self) {
            if matches!(self.child.try_wait(), Ok(None)) {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }
    }

    impl Captured {
        fn summary(&self) -> String {
            format!(
                "exit={:?}\nstdout:\n{}\nstderr:\n{}",
                self.status.code(),
                self.stdout,
                self.stderr
            )
        }
    }

    pub fn main() -> i32 {
        let args = env::args().skip(1).collect::<Vec<_>>();
        if args.first().map(String::as_str) == Some(SENDER_MODE) {
            return sender_main(&args[1..]);
        }

        let mut failed = false;
        let cases: [TestCase; 4] = [
            (
                "ctrl-c cancellation emits terminal JSON and exits 130",
                ctrl_c_cancellation,
            ),
            (
                "ctrl-break cancellation emits terminal JSON and exits 149",
                ctrl_break_cancellation,
            ),
            ("second ctrl-c forces exit 130", second_ctrl_c_forces_exit),
            (
                "second ctrl-break forces exit 149",
                second_ctrl_break_forces_exit,
            ),
        ];
        for (name, case) in cases {
            match case() {
                CaseOutcome::Passed => println!("PASS {name}"),
                CaseOutcome::Skipped(reason) => {
                    println!("SKIP {name}: {reason}");
                }
                CaseOutcome::Failed(reason) => {
                    failed = true;
                    eprintln!("FAIL {name}: {reason}");
                }
            }
        }
        i32::from(failed)
    }

    fn ctrl_c_cancellation() -> CaseOutcome {
        first_signal_case("ctrl-c", CTRL_C_EVENT, 130)
    }

    fn ctrl_break_cancellation() -> CaseOutcome {
        first_signal_case("ctrl-break", CTRL_BREAK_EVENT, 149)
    }

    fn first_signal_case(label: &str, event: u32, expected_exit: i32) -> CaseOutcome {
        let paths = TempPaths::new(label);
        let result = (|| -> Result<(), String> {
            let mut target = Target::spawn(false, &paths)?;
            target.wait_for_marker(&paths.ready, Duration::from_secs(10))?;
            send_event(target.pid(), event)?;
            let captured = target.wait_for_exit(Duration::from_secs(15))?;
            assert_exit(&captured, expected_exit)?;
            assert_cancelled_json(&captured)?;
            assert_stderr_markers(&captured)?;
            Ok(())
        })();
        paths.cleanup();
        match result {
            Ok(()) => CaseOutcome::Passed,
            Err(reason) if reason.starts_with("SKIP: ") => CaseOutcome::Skipped(reason),
            Err(reason) => CaseOutcome::Failed(reason),
        }
    }

    fn second_ctrl_c_forces_exit() -> CaseOutcome {
        second_signal_case("second-ctrl-c", CTRL_C_EVENT, 130)
    }

    fn second_ctrl_break_forces_exit() -> CaseOutcome {
        second_signal_case("second-ctrl-break", CTRL_BREAK_EVENT, 149)
    }

    fn second_signal_case(label: &str, event: u32, expected_exit: i32) -> CaseOutcome {
        let paths = TempPaths::new(label);
        let result = (|| -> Result<(), String> {
            let mut target = Target::spawn(true, &paths)?;
            target.wait_for_marker(&paths.ready, Duration::from_secs(10))?;
            send_event(target.pid(), event)?;
            target.wait_for_marker(&paths.cancelled, Duration::from_secs(10))?;
            target.ensure_running()?;

            send_event(target.pid(), event)?;
            let captured = target.wait_for_exit(Duration::from_secs(10))?;
            assert_exit(&captured, expected_exit)?;
            assert_no_final_json(&captured)?;
            assert_stderr_markers(&captured)?;
            Ok(())
        })();
        paths.cleanup();
        match result {
            Ok(()) => CaseOutcome::Passed,
            Err(reason) if reason.starts_with("SKIP: ") => CaseOutcome::Skipped(reason),
            Err(reason) => CaseOutcome::Failed(reason),
        }
    }

    fn assert_exit(captured: &Captured, expected: i32) -> Result<(), String> {
        if captured.status.code() == Some(expected) {
            Ok(())
        } else {
            Err(format!(
                "expected exit {expected}, got {:?}\n{}",
                captured.status.code(),
                captured.summary()
            ))
        }
    }

    fn assert_cancelled_json(captured: &Captured) -> Result<(), String> {
        let payload: Value = serde_json::from_str(captured.stdout.trim()).map_err(|error| {
            format!(
                "stdout is not a single JSON payload: {error}\n{}",
                captured.summary()
            )
        })?;
        if payload["ok"] != false {
            return Err(format!("expected ok=false\n{}", captured.summary()));
        }
        if payload["error"]["code"] != "cancelled" {
            return Err(format!(
                "expected stable cancelled error code\n{}",
                captured.summary()
            ));
        }
        if payload["task"]["status"] != "cancelled" {
            return Err(format!(
                "expected terminal cancelled task snapshot\n{}",
                captured.summary()
            ));
        }
        if payload["task"]["finishedAtMs"].as_u64().is_none() {
            return Err(format!(
                "expected finishedAtMs in final task snapshot\n{}",
                captured.summary()
            ));
        }
        Ok(())
    }

    fn assert_no_final_json(captured: &Captured) -> Result<(), String> {
        if captured.stdout.trim().is_empty() {
            Ok(())
        } else {
            Err(format!(
                "forced exit should not emit a final JSON payload\n{}",
                captured.summary()
            ))
        }
    }

    fn assert_stderr_markers(captured: &Captured) -> Result<(), String> {
        if captured.stderr.contains("signal-test: task started")
            && captured
                .stderr
                .contains("signal-test: cancellation observed")
        {
            Ok(())
        } else {
            Err(format!(
                "missing expected stderr cancellation markers\n{}",
                captured.summary()
            ))
        }
    }

    fn send_event(pid: u32, event: u32) -> Result<(), String> {
        let event_name = match event {
            CTRL_C_EVENT => "ctrl-c",
            CTRL_BREAK_EVENT => "ctrl-break",
            _ => return Err(format!("unsupported console event {event}")),
        };
        let output = Command::new(
            env::current_exe().map_err(|error| format!("locate signal test helper: {error}"))?,
        )
        .arg(SENDER_MODE)
        .arg(pid.to_string())
        .arg(event_name)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| format!("launch console event sender: {error}"))?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        if output.status.code() == Some(SENDER_SKIP_CODE) {
            return Err(format!("SKIP: {}", stderr.trim()));
        }
        if !output.status.success() {
            return Err(format!(
                "console event sender failed with {:?}: {stderr}",
                output.status.code()
            ));
        }
        Ok(())
    }

    fn sender_main(args: &[String]) -> i32 {
        let Some(pid) = args.first().and_then(|value| value.parse::<u32>().ok()) else {
            eprintln!("sender: missing target process id");
            return 2;
        };
        let event = match args.get(1).map(String::as_str) {
            Some("ctrl-c") => CTRL_C_EVENT,
            Some("ctrl-break") => CTRL_BREAK_EVENT,
            _ => {
                eprintln!("sender: missing console event kind");
                return 2;
            }
        };

        unsafe {
            let _ = FreeConsole();
            if AttachConsole(pid) == 0 {
                eprintln!(
                    "cannot attach to target console: {}",
                    std::io::Error::last_os_error()
                );
                return SENDER_SKIP_CODE;
            }
            if SetConsoleCtrlHandler(Some(ignore_console_control), 1) == 0 {
                let error = std::io::Error::last_os_error();
                let _ = FreeConsole();
                eprintln!("cannot install sender console handler: {error}");
                return SENDER_SKIP_CODE;
            }

            let process_group = if event == CTRL_BREAK_EVENT { pid } else { 0 };
            if GenerateConsoleCtrlEvent(event, process_group) == 0 {
                let error = std::io::Error::last_os_error();
                let _ = FreeConsole();
                eprintln!("cannot deliver console event: {error}");
                return SENDER_SKIP_CODE;
            }
            thread::sleep(Duration::from_millis(50));
            let _ = FreeConsole();
        }
        0
    }

    unsafe extern "system" fn ignore_console_control(_control: u32) -> i32 {
        1
    }

    fn read_pipe(mut pipe: impl Read) -> Vec<u8> {
        let mut data = Vec::new();
        let _ = pipe.read_to_end(&mut data);
        data
    }
}
