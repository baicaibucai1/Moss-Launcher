use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;
use std::sync::{
    Arc, Mutex, RwLock,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_TASK_ID_BYTES: usize = 128;
const DEFAULT_MAX_TASKS: usize = 256;

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TaskId(String);

impl TaskId {
    pub fn new(kind: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

        let prefix = kind
            .chars()
            .filter(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
            .take(32)
            .collect::<String>();
        let prefix = if prefix.is_empty() {
            "task".to_string()
        } else {
            prefix
        };
        let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
        Self(format!(
            "{prefix}-{:x}-{:x}-{sequence:x}",
            std::process::id(),
            unix_nanos()
        ))
    }

    pub fn parse(value: &str) -> Result<Self, TaskIdError> {
        value.parse()
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for TaskId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl FromStr for TaskId {
    type Err = TaskIdError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let value = value.trim();
        if value.is_empty() {
            return Err(TaskIdError("task id is empty"));
        }
        if value.len() > MAX_TASK_ID_BYTES {
            return Err(TaskIdError("task id is too long"));
        }
        if !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        {
            return Err(TaskIdError("task id contains unsupported characters"));
        }
        Ok(Self(value.to_string()))
    }
}

#[derive(Debug, Eq, PartialEq)]
pub struct TaskIdError(&'static str);

impl fmt::Display for TaskIdError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for TaskIdError {}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Pending,
    Running,
    Cancelling,
    Completed,
    Failed,
    Cancelled,
}

impl TaskStatus {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskErrorCode {
    Cancelled,
    Interrupted,
    InvalidPlan,
    DependencyFailed,
    Network,
    Timeout,
    HashMismatch,
    SizeMismatch,
    Io,
    Security,
    Authentication,
    NotFound,
    Unsupported,
    Other,
}

impl TaskErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
            Self::InvalidPlan => "invalid_plan",
            Self::DependencyFailed => "dependency_failed",
            Self::Network => "network",
            Self::Timeout => "timeout",
            Self::HashMismatch => "hash_mismatch",
            Self::SizeMismatch => "size_mismatch",
            Self::Io => "io",
            Self::Security => "security",
            Self::Authentication => "authentication",
            Self::NotFound => "not_found",
            Self::Unsupported => "unsupported",
            Self::Other => "other",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskError {
    pub code: TaskErrorCode,
    pub message: String,
}

impl TaskError {
    pub fn new(code: TaskErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskFailure {
    pub error: TaskError,
}

impl TaskFailure {
    pub fn new(code: TaskErrorCode, message: impl Into<String>) -> Self {
        Self {
            error: TaskError::new(code, message),
        }
    }
}

impl fmt::Display for TaskFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{}: {}",
            self.error.code.as_str(),
            self.error.message
        )
    }
}

impl std::error::Error for TaskFailure {}

pub fn task_failure(code: TaskErrorCode, message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(TaskFailure::new(code, message))
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeStep {
    pub id: String,
    pub status: crate::plan::StepStatus,
    pub elapsed_ms: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskSnapshot {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runtime_steps: Vec<RuntimeStep>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_files: Vec<PendingPackFile>,
    pub id: TaskId,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    #[serde(default)]
    pub recovery: RecoveryStats,
    pub status: TaskStatus,
    pub phase: String,
    pub completed_steps: u64,
    pub total_steps: u64,
    pub completed_bytes: u64,
    pub total_bytes: u64,
    pub speed_bps: u64,
    pub error: Option<TaskError>,
    pub started_at_ms: u64,
    pub finished_at_ms: Option<u64>,
}

impl TaskSnapshot {
    pub fn is_terminal(&self) -> bool {
        self.status.is_terminal()
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryStats {
    #[serde(default)]
    pub cached_files: u64,
    pub switches: u32,
    pub resumed_bytes: u64,
    pub repaired_files: u32,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingPackFile {
    pub name: String,
    pub page: String,
    pub size: u64,
    pub mismatch: bool,
}

struct TaskData {
    runtime_steps: Vec<RuntimeStep>,
    pending_files: Vec<PendingPackFile>,
    recovery: RecoveryStats,
    instance_id: Option<String>,
    // Fixed-size time buckets count actual network bytes, never cached files.
    transfer: Option<TransferMeter>,
    status: TaskStatus,
    phase: String,
    completed_steps: u64,
    total_steps: u64,
    completed_bytes: u64,
    total_bytes: u64,
    speed_bps: u64,
    error: Option<TaskError>,
    started_at_ms: u64,
    finished_at_ms: Option<u64>,
}

#[derive(Default)]
struct TransferMeter {
    buckets: [(u64, u64); 8],
}

impl TransferMeter {
    fn record(&mut self, elapsed_ms: u64, bytes: u64) {
        let tick = elapsed_ms / 250;
        let bucket = &mut self.buckets[(tick % 8) as usize];
        if bucket.0 != tick {
            *bucket = (tick, 0);
        }
        bucket.1 = bucket.1.saturating_add(bytes);
    }

    fn speed(&self, elapsed_ms: u64) -> u64 {
        let tick = elapsed_ms / 250;
        let bytes = self
            .buckets
            .iter()
            .filter(|(t, _)| tick.saturating_sub(*t) < 8)
            .map(|(_, bytes)| bytes)
            .sum::<u64>();
        bytes.saturating_mul(1000) / elapsed_ms.clamp(250, 2000)
    }
}

struct TaskInner {
    id: TaskId,
    kind: String,
    data: Mutex<TaskData>,
    started: Instant,
    cancel: CancelToken,
}

impl TaskInner {
    fn record_speed(&self, data: &mut TaskData) {
        let elapsed_ms = self.started.elapsed().as_millis().max(1) as u64;
        data.speed_bps = data
            .completed_bytes
            .saturating_mul(1000)
            .checked_div(elapsed_ms)
            .unwrap_or(0);
    }

    fn snapshot(&self) -> TaskSnapshot {
        let data = self
            .data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        TaskSnapshot {
            id: self.id.clone(),
            kind: self.kind.clone(),
            instance_id: data.instance_id.clone(),
            runtime_steps: data.runtime_steps.clone(),
            recovery: data.recovery.clone(),
            pending_files: data.pending_files.clone(),
            status: data.status,
            phase: data.phase.clone(),
            completed_steps: data.completed_steps,
            total_steps: data.total_steps,
            completed_bytes: data.completed_bytes,
            total_bytes: data.total_bytes,
            speed_bps: match &data.transfer {
                Some(_) if data.status.is_terminal() => 0,
                Some(meter) => meter.speed(self.started.elapsed().as_millis() as u64),
                None => data.speed_bps,
            },
            error: data.error.clone(),
            started_at_ms: data.started_at_ms,
            finished_at_ms: data.finished_at_ms,
        }
    }

    fn begin(&self) -> bool {
        let mut data = self
            .data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if data.status != TaskStatus::Pending {
            return false;
        }
        data.status = TaskStatus::Running;
        true
    }

    fn cancel(&self) -> bool {
        let mut data = self
            .data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match data.status {
            TaskStatus::Pending => {
                self.cancel.cancel();
                data.status = TaskStatus::Cancelled;
                data.error = Some(TaskError::new(
                    TaskErrorCode::Cancelled,
                    "task was cancelled before it started",
                ));
                self.finish(&mut data);
                true
            }
            TaskStatus::Running => {
                self.cancel.cancel();
                data.status = TaskStatus::Cancelling;
                true
            }
            TaskStatus::Cancelling => true,
            TaskStatus::Completed | TaskStatus::Failed | TaskStatus::Cancelled => false,
        }
    }

    fn complete(&self) -> bool {
        let mut data = self
            .data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !matches!(data.status, TaskStatus::Running | TaskStatus::Cancelling) {
            return false;
        }
        data.status = TaskStatus::Completed;
        data.error = None;
        self.finish(&mut data);
        true
    }

    fn fail(&self, error: TaskError) -> bool {
        let mut data = self
            .data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match data.status {
            TaskStatus::Running => {
                data.status = TaskStatus::Failed;
                data.error = Some(error);
                self.finish(&mut data);
                true
            }
            TaskStatus::Cancelling => {
                data.status = TaskStatus::Cancelled;
                data.error = Some(TaskError::new(TaskErrorCode::Cancelled, error.message));
                self.finish(&mut data);
                true
            }
            TaskStatus::Pending
            | TaskStatus::Completed
            | TaskStatus::Failed
            | TaskStatus::Cancelled => false,
        }
    }

    fn mark_cancelled(&self, error: Option<TaskError>) -> bool {
        let mut data = self
            .data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if data.status.is_terminal() {
            return false;
        }
        self.cancel.cancel();
        data.status = TaskStatus::Cancelled;
        data.error = error.or_else(|| {
            Some(TaskError::new(
                TaskErrorCode::Cancelled,
                "task was cancelled",
            ))
        });
        self.finish(&mut data);
        true
    }

    fn interrupted(&self) {
        self.cancel.cancel();
        let mut data = self
            .data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if data.status.is_terminal() {
            return;
        }
        if data.status == TaskStatus::Cancelling {
            data.status = TaskStatus::Cancelled;
            data.error = Some(TaskError::new(
                TaskErrorCode::Cancelled,
                "task stopped while cancellation was in progress",
            ));
        } else {
            data.status = TaskStatus::Failed;
            data.error = Some(TaskError::new(
                TaskErrorCode::Interrupted,
                "task ended without reporting a terminal state",
            ));
        }
        self.finish(&mut data);
    }

    fn finish(&self, data: &mut TaskData) {
        data.pending_files.clear();
        self.record_speed(data);
        if data.finished_at_ms.is_none() {
            data.finished_at_ms = Some(unix_millis());
        }
    }

    fn update_active_data(&self, update: impl FnOnce(&mut TaskData)) {
        let mut data = self
            .data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if data.status.is_terminal() {
            return;
        }
        update(&mut data);
    }
}

#[derive(Clone)]
pub struct TaskHandle {
    inner: Arc<TaskInner>,
}

impl TaskHandle {
    pub fn id(&self) -> &TaskId {
        &self.inner.id
    }

    pub fn kind(&self) -> &str {
        &self.inner.kind
    }

    pub fn snapshot(&self) -> TaskSnapshot {
        self.inner.snapshot()
    }

    pub fn status(&self) -> TaskStatus {
        self.snapshot().status
    }

    pub fn cancel(&self) -> bool {
        self.inner.cancel()
    }

    pub fn context(&self) -> TaskContext {
        TaskContext { task: self.clone() }
    }

    pub fn bind_instance(&self, id: &str) {
        self.inner.update_active_data(|data| {
            data.instance_id.get_or_insert_with(|| id.to_owned());
        });
    }

    pub fn set_phase(&self, phase: impl Into<String>) {
        let phase = phase.into();
        self.inner.update_active_data(|data| {
            if data.transfer.is_some() && data.phase != phase {
                data.completed_steps = 0;
                data.total_steps = 0;
                data.completed_bytes = 0;
                data.total_bytes = 0;
            }
            data.phase = phase;
        });
    }

    pub fn set_steps(&self, completed: u64, total: u64) {
        self.inner.update_active_data(|data| {
            data.total_steps = total;
            data.completed_steps = completed.min(total);
        });
    }

    pub fn set_bytes(&self, completed: u64, total: u64) {
        self.inner.update_active_data(|data| {
            data.completed_bytes = completed;
            data.total_bytes = total;
            self.inner.record_speed(data);
        });
    }

    pub fn add_bytes(&self, bytes: u64, total: u64) {
        self.inner.update_active_data(|data| {
            data.completed_bytes = data.completed_bytes.saturating_add(bytes);
            data.total_bytes = total;
            self.inner.record_speed(data);
        });
    }
}

#[derive(Clone)]
pub struct TaskContext {
    task: TaskHandle,
}

impl TaskContext {
    pub(crate) fn set_pending_files(&self, files: Vec<PendingPackFile>) {
        self.task.inner.update_active_data(|data| {
            if data.status != TaskStatus::Cancelling {
                data.phase = if files.is_empty() {
                    "checking"
                } else {
                    "waiting-pack-files"
                }
                .into();
                data.pending_files = files;
            }
        });
    }
    pub fn id(&self) -> TaskId {
        self.task.id().clone()
    }

    pub fn handle(&self) -> &TaskHandle {
        &self.task
    }

    pub fn cancel_requested(&self) -> bool {
        self.task.inner.cancel.is_cancelled()
    }

    pub(crate) fn record_cache_hits(&self, count: u64) {
        self.task.inner.update_active_data(|data| {
            data.recovery.cached_files = data.recovery.cached_files.saturating_add(count)
        });
    }

    pub(crate) fn update_runtime_steps(&self, update: impl FnOnce(&mut Vec<RuntimeStep>)) {
        self.task
            .inner
            .update_active_data(|data| update(&mut data.runtime_steps));
    }

    pub fn cancel_token(&self) -> CancelToken {
        let mut token = self.task.inner.cancel.clone();
        if matches!(
            self.task.inner.kind.as_str(),
            "game-install"
                | "prepare-game"
                | "game-launch"
                | "version-install"
                | "loader-install"
                | "version-launch"
        ) {
            token.progress = Arc::downgrade(&self.task.inner);
        }
        token
    }

    pub fn check_cancelled(&self) -> Result<()> {
        if self.cancel_requested() {
            Err(anyhow::Error::new(TaskCancelled))
        } else {
            Ok(())
        }
    }

    pub fn set_phase(&self, phase: impl Into<String>) {
        self.task.set_phase(phase);
    }

    pub fn set_steps(&self, completed: u64, total: u64) {
        self.task.set_steps(completed, total);
    }

    pub fn set_bytes(&self, completed: u64, total: u64) {
        self.task.set_bytes(completed, total);
    }

    pub fn add_bytes(&self, bytes: u64, total: u64) {
        self.task.add_bytes(bytes, total);
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct TaskCancelled;

impl fmt::Display for TaskCancelled {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("task cancelled")
    }
}

impl std::error::Error for TaskCancelled {}

pub fn is_cancelled_error(error: &anyhow::Error) -> bool {
    if error.chain().any(|source| {
        source
            .downcast_ref::<TaskFailure>()
            .is_some_and(|failure| failure.error.code == TaskErrorCode::Cancelled)
    }) {
        return true;
    }
    error
        .chain()
        .any(|source| source.downcast_ref::<TaskCancelled>().is_some())
}

pub fn task_error_code(error: &anyhow::Error) -> Option<TaskErrorCode> {
    if let Some(failure) = error
        .chain()
        .find_map(|source| source.downcast_ref::<TaskFailure>())
    {
        return Some(failure.error.code);
    }
    if is_cancelled_error(error) {
        return Some(TaskErrorCode::Cancelled);
    }
    None
}

pub struct TaskRun {
    task: TaskHandle,
    settled: bool,
}

impl TaskRun {
    pub fn task(&self) -> &TaskHandle {
        &self.task
    }

    pub fn context(&self) -> TaskContext {
        self.task.context()
    }

    pub fn complete(mut self) {
        self.task.inner.complete();
        self.settled = true;
    }

    pub fn fail(mut self, code: TaskErrorCode, message: impl Into<String>) {
        self.task.inner.fail(TaskError::new(code, message.into()));
        self.settled = true;
    }

    pub fn cancelled(mut self) {
        self.task.inner.mark_cancelled(None);
        self.settled = true;
    }
}

impl Drop for TaskRun {
    fn drop(&mut self) {
        if !self.settled {
            self.task.inner.interrupted();
        }
    }
}

#[derive(Clone)]
pub struct CancelToken {
    cancelled: Arc<AtomicBool>,
    progress: std::sync::Weak<TaskInner>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
            progress: std::sync::Weak::new(),
        }
    }

    pub(crate) fn begin_stage(&self, phase: &str, total: usize) {
        if let Some(task) = self.progress.upgrade() {
            task.update_active_data(|data| {
                if data.status == TaskStatus::Cancelling {
                    return;
                }
                data.phase = phase.to_owned();
                data.total_steps = total as u64;
                data.completed_steps = 0;
                data.total_bytes = 0;
                data.completed_bytes = 0;
                data.transfer = Some(TransferMeter::default());
            });
        }
    }

    pub(crate) fn finish_file(&self) {
        if let Some(task) = self.progress.upgrade() {
            task.update_active_data(|data| {
                data.completed_steps = (data.completed_steps + 1).min(data.total_steps);
            });
        }
    }

    pub(crate) fn record_cache_hits(&self, count: u64) {
        if count > 0
            && let Some(task) = self.progress.upgrade()
        {
            task.update_active_data(|data| {
                data.recovery.cached_files = data.recovery.cached_files.saturating_add(count)
            });
        }
    }

    // An explicit install or repair always verifies the full asset set.
    pub(crate) fn reuse_assets(&self) -> bool {
        self.progress.upgrade().is_some_and(|t| {
            matches!(
                t.kind.as_str(),
                "game-launch" | "prepare-game" | "version-launch"
            )
        })
    }

    pub(crate) fn record_download(&self, switched: bool, repaired: bool, resumed: u64) {
        if (switched || repaired || resumed > 0)
            && let Some(task) = self.progress.upgrade()
        {
            task.update_active_data(|data| {
                data.recovery.switches += u32::from(switched);
                data.recovery.repaired_files += u32::from(repaired);
                data.recovery.resumed_bytes = data.recovery.resumed_bytes.saturating_add(resumed);
            });
        }
    }

    pub(crate) fn transferred(&self, bytes: u64, written: u64, total: u64) {
        if let Some(task) = self.progress.upgrade() {
            task.update_active_data(|data| {
                let meter = data.transfer.get_or_insert_default();
                meter.record(task.started.elapsed().as_millis() as u64, bytes);
                if data.total_steps > 0 {
                    data.completed_bytes = data.completed_bytes.saturating_add(bytes);
                } else {
                    data.completed_bytes = written;
                    data.total_bytes = total;
                }
            });
        }
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            Err(anyhow::Error::new(TaskCancelled))
        } else {
            Ok(())
        }
    }
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone)]
pub struct TaskRegistry {
    inner: Arc<TaskRegistryInner>,
}

struct TaskRegistryInner {
    tasks: RwLock<HashMap<TaskId, TaskHandle>>,
    max_tasks: usize,
    sequence: Mutex<u64>,
}

impl Default for TaskRegistry {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_TASKS)
    }
}

impl TaskRegistry {
    /// Creates a registry that retains at most `max_tasks` task snapshots.
    ///
    /// The limit applies to terminal history. Active tasks are never evicted,
    /// so `max_tasks` is not a hard concurrency limit.
    pub fn new(max_tasks: usize) -> Self {
        Self {
            inner: Arc::new(TaskRegistryInner {
                tasks: RwLock::new(HashMap::new()),
                max_tasks: max_tasks.max(1),
                sequence: Mutex::new(0),
            }),
        }
    }

    pub fn create(&self, kind: impl Into<String>) -> TaskHandle {
        let kind = kind.into();
        let id = TaskId::new(&kind);
        let start = Instant::now();
        let handle = TaskHandle {
            inner: Arc::new(TaskInner {
                id: id.clone(),
                kind,
                data: Mutex::new(TaskData {
                    runtime_steps: Vec::new(),
                    recovery: RecoveryStats::default(),
                    pending_files: Vec::new(),
                    instance_id: None,
                    transfer: None,
                    status: TaskStatus::Pending,
                    phase: "pending".to_string(),
                    completed_steps: 0,
                    total_steps: 0,
                    completed_bytes: 0,
                    total_bytes: 0,
                    speed_bps: 0,
                    error: None,
                    started_at_ms: unix_millis(),
                    finished_at_ms: None,
                }),
                started: start,
                cancel: CancelToken::new(),
            }),
        };
        self.insert(handle.clone());
        handle
    }

    pub fn start(&self, kind: impl Into<String>) -> TaskRun {
        let task = self.create(kind);
        task.inner.begin();
        TaskRun {
            task,
            settled: false,
        }
    }

    pub fn get(&self, id: &TaskId) -> Option<TaskHandle> {
        self.inner
            .tasks
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(id)
            .cloned()
    }

    pub fn snapshot(&self, id: &TaskId) -> Option<TaskSnapshot> {
        self.get(id).map(|task| task.snapshot())
    }

    pub fn cancel(&self, id: &TaskId) -> Option<TaskSnapshot> {
        let task = self.get(id)?;
        task.cancel();
        Some(task.snapshot())
    }

    pub fn list(&self) -> Vec<TaskSnapshot> {
        let mut snapshots = self
            .inner
            .tasks
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .map(TaskHandle::snapshot)
            .collect::<Vec<_>>();
        snapshots.sort_by_key(|snapshot| std::cmp::Reverse(snapshot.started_at_ms));
        snapshots
    }

    pub fn active_count(&self) -> usize {
        self.inner
            .tasks
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .filter(|task| !task.status().is_terminal())
            .count()
    }

    pub fn has_active_tasks(&self) -> bool {
        self.active_count() > 0
    }

    pub fn cancel_all(&self) {
        for task in self.list().into_iter().filter(|task| !task.is_terminal()) {
            if let Some(task) = self.get(&task.id) {
                task.cancel();
            }
        }
    }

    #[cfg(test)]
    fn start_game_install(&self) -> TaskRun {
        let run = self.start("game-install");
        run.context().cancel_token().begin_stage("assets", 6);
        run
    }

    fn insert(&self, task: TaskHandle) {
        let mut tasks = self
            .inner
            .tasks
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        tasks.insert(task.id().clone(), task);
        if tasks.len() <= self.inner.max_tasks {
            return;
        }

        let mut terminal = tasks
            .values()
            .filter(|task| task.status().is_terminal())
            .map(|task| {
                let snapshot = task.snapshot();
                (snapshot.id, snapshot.started_at_ms)
            })
            .collect::<Vec<_>>();
        terminal.sort_by_key(|(_, started)| *started);
        for (id, _) in terminal {
            if tasks.len() <= self.inner.max_tasks {
                break;
            }
            tasks.remove(&id);
        }
    }
}

pub fn next_task_sequence(registry: &TaskRegistry) -> u64 {
    let mut sequence = registry
        .inner
        .sequence
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *sequence = sequence.saturating_add(1);
    *sequence
}

pub fn wait_for_terminal(task: &TaskHandle, timeout: Duration) -> Option<TaskSnapshot> {
    let started = Instant::now();
    loop {
        let snapshot = task.snapshot();
        if snapshot.is_terminal() {
            return Some(snapshot);
        }
        if started.elapsed() >= timeout {
            return None;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or_default()
}

fn unix_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{
        CancelToken, TaskContext, TaskErrorCode, TaskId, TaskRegistry, TaskStatus,
        is_cancelled_error, wait_for_terminal,
    };
    use std::str::FromStr;
    use std::sync::{
        Arc, Barrier,
        atomic::{AtomicBool, Ordering},
    };
    use std::thread;
    use std::time::Duration;

    #[test]
    fn lifecycle_reaches_completed_with_progress() {
        let registry = TaskRegistry::default();
        let run = registry.start("unit");
        let context = run.context();
        context.set_phase("working");
        context.set_steps(1, 3);
        context.set_bytes(64, 128);

        let running = registry
            .snapshot(run.task().id())
            .expect("task should be queryable");
        assert_eq!(running.status, TaskStatus::Running);
        assert_eq!(running.phase, "working");
        assert_eq!(running.completed_steps, 1);
        assert_eq!(running.total_steps, 3);
        assert_eq!(running.completed_bytes, 64);
        assert!(running.finished_at_ms.is_none());

        let id = run.task().id().clone();
        run.complete();
        let completed = registry
            .snapshot(&id)
            .expect("task should remain queryable");
        assert_eq!(completed.status, TaskStatus::Completed);
        assert!(completed.finished_at_ms.is_some());
        assert!(completed.error.is_none());
    }

    #[test]
    fn cancellation_is_cooperative_and_terminal() {
        let registry = TaskRegistry::default();
        let run = registry.start("cancellable");
        let context = run.context();
        let reached = Arc::new(Barrier::new(2));

        let worker = {
            let context = context.clone();
            let reached = Arc::clone(&reached);
            thread::spawn(move || {
                reached.wait();
                while !context.cancel_requested() {
                    thread::sleep(Duration::from_millis(2));
                }
                assert!(is_cancelled_error(
                    &context.check_cancelled().expect_err("must be cancelled")
                ));
            })
        };
        reached.wait();
        let snapshot = registry.cancel(run.task().id()).expect("task exists");
        assert_eq!(snapshot.status, TaskStatus::Cancelling);
        worker.join().expect("worker");

        let task = run.task().clone();
        run.cancelled();
        let snapshot =
            wait_for_terminal(&task, Duration::from_secs(1)).expect("snapshot should be available");
        assert_eq!(snapshot.status, TaskStatus::Cancelled);
        assert_eq!(
            snapshot.error.as_ref().map(|error| error.code),
            Some(TaskErrorCode::Cancelled)
        );
    }

    #[test]
    fn cancel_all_requests_cancellation_for_every_active_task_only() {
        let registry = TaskRegistry::default();
        let first = registry.start_game_install();
        let first_id = first.task().id().clone();
        let second = registry.start("game-install");
        let second_id = second.task().id().clone();
        registry.cancel_all();
        assert_eq!(
            registry.snapshot(&first_id).unwrap().status,
            TaskStatus::Cancelling
        );
        assert_eq!(
            registry.snapshot(&second_id).unwrap().status,
            TaskStatus::Cancelling
        );
        first.cancelled();
        second.cancelled();
        registry.cancel_all();
        assert!(
            registry
                .list()
                .iter()
                .all(|task| task.status == TaskStatus::Cancelled)
        );
    }

    #[test]
    fn failed_install_keeps_original_instance_for_retry() {
        let run = TaskRegistry::default().start_game_install();
        let task = run.task().clone();
        task.bind_instance("original");
        task.bind_instance("other");
        run.fail(super::TaskErrorCode::Network, "timeout");
        let value = serde_json::to_value(task.snapshot()).unwrap();
        assert_eq!(value["instanceId"], "original");
    }

    #[test]
    fn set_phase_can_distinguish_asset_transfer_from_loader_installation() {
        let run = TaskRegistry::default().start_game_install();
        run.context().set_phase("installing");
        let snapshot = run.task().snapshot();
        assert_eq!(snapshot.phase, "installing");
        assert_eq!(snapshot.total_steps, 0);
        run.cancelled();
    }

    #[test]
    fn wait_for_terminal_returns_none_when_the_timeout_expires() {
        let registry = TaskRegistry::default();
        let run = registry.start("wait-timeout");
        let task = run.task().clone();

        assert!(wait_for_terminal(&task, Duration::from_millis(20)).is_none());
        assert_eq!(task.status(), TaskStatus::Running);
        run.complete();
    }

    #[test]
    fn dropping_a_running_guard_marks_the_task_failed() {
        let registry = TaskRegistry::default();
        let run = registry.start("abnormal");
        let id = run.task().id().clone();
        let context = run.context();
        drop(run);

        assert!(context.cancel_token().is_cancelled());
        let snapshot = registry.snapshot(&id).expect("task remains queryable");
        assert_eq!(snapshot.status, TaskStatus::Failed);
        assert_eq!(
            snapshot.error.as_ref().map(|error| error.code),
            Some(TaskErrorCode::Interrupted)
        );
        assert!(snapshot.finished_at_ms.is_some());
    }

    #[test]
    fn duplicate_and_late_transitions_are_idempotent() {
        let registry = TaskRegistry::default();
        let run = registry.start("transitions");
        let task = run.task().clone();
        run.complete();

        assert!(!task.inner.complete());
        assert!(
            !task
                .inner
                .fail(super::TaskError::new(TaskErrorCode::Other, "late"))
        );
        assert!(!task.cancel());
        assert_eq!(task.status(), TaskStatus::Completed);
    }

    #[test]
    fn failing_while_cancelling_ends_as_cancelled() {
        let registry = TaskRegistry::default();
        let run = registry.start("cancel-fail");
        let task = run.task().clone();
        assert!(task.cancel());
        assert!(task.inner.fail(super::TaskError::new(
            TaskErrorCode::Network,
            "network failed while cancelling"
        )));
        assert_eq!(task.status(), TaskStatus::Cancelled);
        assert_eq!(
            task.snapshot().error.map(|error| error.code),
            Some(TaskErrorCode::Cancelled)
        );
        let task = run.task().clone();
        run.cancelled();
        assert_eq!(task.status(), TaskStatus::Cancelled);
    }

    #[test]
    fn completion_wins_when_cancellation_arrives_after_the_work_finishes() {
        let registry = TaskRegistry::default();
        let run = registry.start("late-cancel");
        let task = run.task().clone();

        assert!(task.cancel());
        assert_eq!(task.status(), TaskStatus::Cancelling);
        run.complete();

        assert_eq!(task.status(), TaskStatus::Completed);
        assert!(task.snapshot().error.is_none());
    }

    #[test]
    fn pending_cancellation_never_enters_running() {
        let registry = TaskRegistry::default();
        let task = registry.create("pending");
        assert_eq!(task.status(), TaskStatus::Pending);
        assert!(task.cancel());
        assert_eq!(task.status(), TaskStatus::Cancelled);
        assert!(!task.inner.begin());
    }

    #[test]
    fn task_ids_are_stable_serializable_and_validated() {
        let id = TaskId::new("java install");
        let encoded = serde_json::to_string(&id).expect("serialize task id");
        let decoded: TaskId = serde_json::from_str(&encoded).expect("deserialize task id");
        assert_eq!(id, decoded);
        assert!(TaskId::from_str("../bad").is_err());
        assert!(TaskId::from_str("").is_err());
    }

    #[test]
    fn launch_reports_shared_download_progress_and_cancels_across_workers() {
        let registry = super::TaskRegistry::default();
        let run = registry.start("game-launch");
        let context = run.context();
        let token = context.cancel_token();
        token.begin_stage("assets", 3890);
        let worker = token.clone();
        worker.transferred(4096, 4096, 4096);
        worker.finish_file();
        let snapshot = registry.snapshot(&context.id()).unwrap();
        assert_eq!(snapshot.phase, "assets");
        assert_eq!((snapshot.completed_steps, snapshot.total_steps), (1, 3890));
        assert_eq!(snapshot.completed_bytes, 4096);
        token.begin_stage("libraries", 27);
        let snapshot = run.task().snapshot();
        assert_eq!((snapshot.completed_steps, snapshot.total_steps), (0, 27));
        assert_eq!(snapshot.completed_bytes, 0);
        registry.cancel(&context.id());
        assert!(worker.check().is_err());
        run.cancelled();
        assert_eq!(context.handle().status(), super::TaskStatus::Cancelled);
    }

    #[test]
    fn game_progress_counts_cached_files_without_inflating_speed() {
        let mut meter = super::TransferMeter::default();
        meter.record(500, 1000);
        meter.record(750, 1000);
        assert_eq!(meter.speed(1000), 2000);
        assert_eq!(meter.speed(3000), 0);
        let run = super::TaskRegistry::default().start("game-install");
        let token = run.context().cancel_token();
        token.begin_stage("assets", 2);
        token.finish_file();
        let worker = token.clone();
        std::thread::spawn(move || {
            worker.transferred(400, 400, 400);
            worker.finish_file();
        })
        .join()
        .unwrap();
        let snapshot = run.task().snapshot();
        assert_eq!(
            (
                snapshot.completed_steps,
                snapshot.total_steps,
                snapshot.completed_bytes
            ),
            (2, 2, 400)
        );
        token.begin_stage("libraries", 10);
        assert_eq!(run.task().snapshot().completed_bytes, 0);
    }

    #[test]
    fn cancel_token_is_shared_between_threads() {
        let token = CancelToken::new();
        let flag = Arc::new(AtomicBool::new(false));
        let worker = {
            let token = token.clone();
            let flag = Arc::clone(&flag);
            thread::spawn(move || {
                while !token.is_cancelled() {
                    thread::sleep(Duration::from_millis(1));
                }
                flag.store(true, Ordering::SeqCst);
            })
        };
        token.cancel();
        worker.join().expect("worker");
        assert!(flag.load(Ordering::SeqCst));
    }

    #[test]
    fn task_context_clone_keeps_the_same_task_id() {
        let registry = TaskRegistry::default();
        let run = registry.start("clone");
        let context = run.context();
        let cloned: TaskContext = context.clone();
        assert_eq!(context.id(), cloned.id());
        run.complete();
    }

    #[test]
    fn late_progress_cannot_mutate_a_terminal_snapshot() {
        let registry = TaskRegistry::default();
        let run = registry.start("late-progress");
        let context = run.context();
        context.set_phase("running");
        context.set_steps(1, 2);
        context.set_bytes(16, 32);
        let task = run.task().clone();
        run.complete();
        let completed = task.snapshot();

        context.set_phase("late");
        context.set_steps(99, 99);
        context.add_bytes(4096, 4096);

        assert_eq!(task.snapshot(), completed);
    }
}
