use launcher_core::CancelToken;
use std::collections::BTreeMap;
use std::sync::{
    Mutex, OnceLock,
    atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
};
use std::time::Duration;

static SIGNAL: AtomicU32 = AtomicU32::new(0);
static CANCELLED_REGISTERED: AtomicBool = AtomicBool::new(false);
static REGISTRY: OnceLock<TaskRegistry> = OnceLock::new();
static MONITOR: OnceLock<()> = OnceLock::new();
static INSTALLED: OnceLock<bool> = OnceLock::new();

struct TaskRegistry {
    next_id: AtomicUsize,
    tasks: Mutex<BTreeMap<usize, CancelToken>>,
}

impl TaskRegistry {
    fn new() -> Self {
        Self {
            next_id: AtomicUsize::new(1),
            tasks: Mutex::new(BTreeMap::new()),
        }
    }
}

pub struct TaskCancellation {
    id: usize,
}

impl Drop for TaskCancellation {
    fn drop(&mut self) {
        if let Ok(mut tasks) = registry().tasks.lock() {
            tasks.remove(&self.id);
        }
    }
}

pub fn install() -> bool {
    *INSTALLED.get_or_init(|| {
        let installed = platform::install();
        start_monitor();
        installed
    })
}

pub fn register(token: &CancelToken) -> TaskCancellation {
    let registry = registry();
    let id = registry.next_id.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut tasks) = registry.tasks.lock() {
        tasks.insert(id, token.clone());
    }
    if interrupted() {
        token.cancel();
    }
    TaskCancellation { id }
}

pub fn interrupted() -> bool {
    SIGNAL.load(Ordering::Acquire) != 0
}

pub fn signal_number() -> Option<u32> {
    let signal = SIGNAL.load(Ordering::Acquire);
    (signal != 0).then_some(signal)
}

pub(crate) fn cancelled_exit_code(signal: Option<u32>) -> i32 {
    signal
        .map(|signal| 128_i32.saturating_add(signal as i32))
        .unwrap_or(130)
}

fn record_first_signal(signal: u32) -> bool {
    SIGNAL
        .compare_exchange(0, signal, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
}

// This is called directly by tests and by the monitor thread. It may lock the
// registry; platform signal handlers must only call record_first_signal.
#[cfg(test)]
fn request_cancellation() {
    record_first_signal(2);
    cancel_registered_tokens();
}

fn cancel_registered_tokens() {
    if CANCELLED_REGISTERED.swap(true, Ordering::AcqRel) {
        return;
    }
    if let Ok(tasks) = registry().tasks.lock() {
        for token in tasks.values() {
            token.cancel();
        }
    }
}

fn start_monitor() {
    MONITOR.get_or_init(|| {
        std::thread::spawn(|| {
            loop {
                if interrupted() {
                    cancel_registered_tokens();
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });
    });
}

fn registry() -> &'static TaskRegistry {
    REGISTRY.get_or_init(TaskRegistry::new)
}

#[cfg(test)]
fn reset_for_test() {
    SIGNAL.store(0, Ordering::Release);
    CANCELLED_REGISTERED.store(false, Ordering::Release);
    if let Ok(mut tasks) = registry().tasks.lock() {
        tasks.clear();
    }
}

#[cfg(windows)]
mod platform {
    use windows_sys::Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, SetConsoleCtrlHandler,
    };
    use windows_sys::Win32::System::Threading::ExitProcess;

    const SIGINT: u32 = 2;
    const SIGBREAK: u32 = 21;

    pub fn install() -> bool {
        unsafe { SetConsoleCtrlHandler(Some(handle_console_control), 1) != 0 }
    }

    pub(super) fn signal_for_console_control(control: u32) -> Option<u32> {
        match control {
            CTRL_C_EVENT => Some(SIGINT),
            CTRL_BREAK_EVENT => Some(SIGBREAK),
            _ => None,
        }
    }

    unsafe extern "system" fn handle_console_control(control: u32) -> i32 {
        let Some(signal) = signal_for_console_control(control) else {
            return 0;
        };
        if super::record_first_signal(signal) {
            return 1;
        }

        // The second event is the documented force-exit path. ExitProcess is a
        // direct kernel transition; it does not allocate, lock, log, or unwind.
        unsafe { ExitProcess(128 + signal) }
    }
}

#[cfg(unix)]
mod platform {
    use std::ffi::c_int;

    const SIGINT: c_int = 2;
    const SIGTERM: c_int = 15;
    const SIG_DFL: usize = 0;

    type SignalHandler = extern "C" fn(c_int);

    #[link(name = "c")]
    unsafe extern "C" {
        #[link_name = "signal"]
        fn install_signal(signal: c_int, handler: SignalHandler) -> usize;
        #[link_name = "signal"]
        fn reset_signal(signal: c_int, handler: usize) -> usize;
        #[link_name = "raise"]
        fn raise_signal(signal: c_int) -> c_int;
        #[link_name = "_exit"]
        fn exit_immediately(status: c_int) -> !;
    }

    pub fn install() -> bool {
        unsafe {
            install_signal(SIGINT, handle_console_control) != usize::MAX
                && install_signal(SIGTERM, handle_console_control) != usize::MAX
        }
    }

    extern "C" fn handle_console_control(signal: c_int) {
        if super::record_first_signal(signal as u32) {
            return;
        }

        // The second signal restores the platform default and re-raises it so
        // the process terminates immediately with the native signal status.
        unsafe {
            reset_signal(signal, SIG_DFL);
            let _ = raise_signal(signal);
            exit_immediately(super::cancelled_exit_code(Some(signal as u32)));
        }
    }
}

#[cfg(not(any(windows, unix)))]
mod platform {
    pub fn install() -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::{
        cancelled_exit_code, interrupted, record_first_signal, register, request_cancellation,
        reset_for_test, signal_number,
    };
    use launcher_core::CancelToken;
    use std::sync::Mutex;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn cancellation_reaches_registered_tokens_and_removes_them_on_drop() {
        let _guard = TEST_LOCK.lock().unwrap();
        reset_for_test();
        let token = CancelToken::new();
        let registration = register(&token);

        request_cancellation();

        assert!(interrupted());
        assert!(token.is_cancelled());
        drop(registration);
        reset_for_test();
        let second = CancelToken::new();
        let _registration = register(&second);
        assert!(!second.is_cancelled());
        reset_for_test();
    }

    #[test]
    fn tasks_registered_after_interrupt_are_cancelled_immediately() {
        let _guard = TEST_LOCK.lock().unwrap();
        reset_for_test();
        request_cancellation();

        let token = CancelToken::new();
        let _registration = register(&token);

        assert!(token.is_cancelled());
        reset_for_test();
    }

    #[test]
    fn first_signal_number_is_recorded_once() {
        let _guard = TEST_LOCK.lock().unwrap();
        reset_for_test();

        assert!(record_first_signal(15));
        assert_eq!(signal_number(), Some(15));
        assert!(!record_first_signal(2));
        assert_eq!(signal_number(), Some(15));

        reset_for_test();
    }

    #[test]
    fn cancellation_exit_codes_follow_the_received_signal() {
        assert_eq!(cancelled_exit_code(Some(2)), 130);
        assert_eq!(cancelled_exit_code(Some(15)), 143);
        assert_eq!(cancelled_exit_code(Some(21)), 149);
        assert_eq!(cancelled_exit_code(None), 130);
    }

    #[cfg(windows)]
    #[test]
    fn windows_console_control_events_map_to_break_and_interrupt() {
        assert_eq!(super::platform::signal_for_console_control(0), Some(2));
        assert_eq!(super::platform::signal_for_console_control(1), Some(21));
        assert_eq!(super::platform::signal_for_console_control(2), None);
    }
}
