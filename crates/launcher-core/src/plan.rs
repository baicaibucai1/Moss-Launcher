use crate::download::classify_task_error;
use crate::task::{TaskContext, TaskError, TaskErrorCode, TaskStatus, is_cancelled_error};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAX_PARALLEL_STEPS: usize = 8;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallStepKind {
    Detect,
    Resolve,
    Compare,
    EnsureBase,
    EnsureLoader,
    Download,
    Extract,
    Apply,
    Verify,
    Commit,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Pending,
    Running,
    Completed,
    Failed,
    Cancelled,
    Skipped,
}

impl StepStatus {
    fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Cancelled | Self::Skipped
        )
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StepProgress {
    pub completed_units: u64,
    pub total_units: u64,
    pub completed_bytes: u64,
    pub total_bytes: u64,
    pub percent: f32,
    pub message: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StepSnapshot {
    pub id: String,
    pub kind: InstallStepKind,
    pub depends_on: Vec<String>,
    pub status: StepStatus,
    pub attempts: u32,
    pub progress: StepProgress,
    pub error: Option<TaskError>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallPlanSnapshot {
    pub id: String,
    pub status: TaskStatus,
    pub steps: Vec<StepSnapshot>,
    pub completed_steps: usize,
    pub total_steps: usize,
    pub started_at_ms: u64,
    pub finished_at_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlanFailure {
    pub code: TaskErrorCode,
    pub step_id: Option<String>,
    pub message: String,
    pub snapshot: InstallPlanSnapshot,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PlanError {
    InvalidPlan(String),
    CyclicDependency(Vec<String>),
    Execution(Box<PlanFailure>),
    Cancelled(InstallPlanSnapshot),
}

impl fmt::Display for PlanError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPlan(message) => write!(formatter, "invalid install plan: {message}"),
            Self::CyclicDependency(steps) => {
                write!(
                    formatter,
                    "install plan contains a dependency cycle: {}",
                    steps.join(", ")
                )
            }
            Self::Execution(failure) => {
                if let Some(step) = &failure.step_id {
                    write!(formatter, "install step {step} failed: {}", failure.message)
                } else {
                    write!(formatter, "install plan failed: {}", failure.message)
                }
            }
            Self::Cancelled(_) => formatter.write_str("install plan was cancelled"),
        }
    }
}

impl std::error::Error for PlanError {}

type StepAction = Arc<dyn Fn(&StepContext) -> Result<()> + Send + Sync>;

pub struct InstallStep {
    id: String,
    kind: InstallStepKind,
    depends_on: Vec<String>,
    max_retries: u32,
    action: StepAction,
}

impl InstallStep {
    pub fn new<F>(
        id: impl Into<String>,
        kind: InstallStepKind,
        depends_on: impl IntoIterator<Item = impl Into<String>>,
        action: F,
    ) -> Self
    where
        F: Fn(&StepContext) -> Result<()> + Send + Sync + 'static,
    {
        Self {
            id: id.into(),
            kind,
            depends_on: depends_on.into_iter().map(Into::into).collect(),
            max_retries: 0,
            action: Arc::new(action),
        }
    }

    pub fn with_retries(mut self, retries: u32) -> Self {
        self.max_retries = retries;
        self
    }

    pub fn id(&self) -> &str {
        &self.id
    }
}

pub struct InstallPlan {
    id: String,
    steps: Vec<InstallStep>,
}

impl InstallPlan {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            steps: Vec::new(),
        }
    }

    pub fn add_step(mut self, step: InstallStep) -> Self {
        self.steps.push(step);
        self
    }

    pub fn validate(&self) -> Result<(), PlanError> {
        validate_steps(&self.steps)
    }

    pub fn run(self, task: &TaskContext) -> Result<InstallPlanSnapshot, PlanError> {
        self.run_with_progress(task, |done, total| task.set_steps(done, total))
    }

    pub(crate) fn run_with_progress(
        self,
        task: &TaskContext,
        progress: impl Fn(u64, u64),
    ) -> Result<InstallPlanSnapshot, PlanError> {
        validate_steps(&self.steps)?;
        let runtime = PlanRuntime::new(&self.id, &self.steps);
        progress(0, self.steps.len() as u64);

        if task.cancel_requested() {
            runtime.cancel_all(&progress);
            return Err(PlanError::Cancelled(runtime.snapshot()));
        }

        let steps = self
            .steps
            .into_iter()
            .map(|step| {
                (
                    step.id.clone(),
                    RuntimeStep {
                        depends_on: step.depends_on,
                        max_retries: step.max_retries,
                        action: step.action,
                    },
                )
            })
            .collect::<HashMap<_, _>>();
        loop {
            let statuses = runtime.statuses();
            runtime.skip_blocked_steps(&statuses);
            let statuses = runtime.statuses();

            if statuses
                .values()
                .all(|status| *status == StepStatus::Completed)
            {
                runtime.finish(TaskStatus::Completed);
                let snapshot = runtime.snapshot();
                progress(snapshot.completed_steps as u64, snapshot.total_steps as u64);
                return Ok(snapshot);
            }

            if task.cancel_requested() {
                runtime.cancel_all(&progress);
                return Err(PlanError::Cancelled(runtime.snapshot()));
            }

            if let Some((id, status)) = statuses
                .iter()
                .find(|(_, status)| matches!(status, StepStatus::Failed | StepStatus::Cancelled))
                .or_else(|| {
                    statuses
                        .iter()
                        .find(|(_, status)| **status == StepStatus::Skipped)
                })
            {
                let code = if *status == StepStatus::Cancelled {
                    TaskErrorCode::Cancelled
                } else if *status == StepStatus::Skipped {
                    TaskErrorCode::DependencyFailed
                } else {
                    runtime
                        .step_error(id)
                        .map(|error| error.code)
                        .unwrap_or(TaskErrorCode::Other)
                };
                let message = runtime
                    .step_error(id)
                    .map(|error| error.message)
                    .unwrap_or_else(|| format!("step ended with {status:?}"));
                runtime.finish(if *status == StepStatus::Cancelled {
                    TaskStatus::Cancelled
                } else {
                    TaskStatus::Failed
                });
                let snapshot = runtime.snapshot();
                return Err(PlanError::Execution(Box::new(PlanFailure {
                    code,
                    step_id: Some(id.clone()),
                    message,
                    snapshot,
                })));
            }

            let ready =
                statuses
                    .iter()
                    .filter_map(|(id, status)| {
                        if *status != StepStatus::Pending {
                            return None;
                        }
                        let step = steps.get(id)?;
                        if step.depends_on.iter().all(|dependency| {
                            statuses.get(dependency) == Some(&StepStatus::Completed)
                        }) {
                            Some(id.clone())
                        } else {
                            None
                        }
                    })
                    .take(MAX_PARALLEL_STEPS)
                    .collect::<Vec<_>>();

            if ready.is_empty() {
                let blocked = statuses
                    .iter()
                    .filter(|(_, status)| **status == StepStatus::Pending)
                    .map(|(id, _)| id.clone())
                    .collect::<Vec<_>>();
                let message = format!(
                    "no executable steps remain; blocked steps: {}",
                    blocked.join(", ")
                );
                runtime.finish(TaskStatus::Failed);
                let snapshot = runtime.snapshot();
                return Err(PlanError::Execution(Box::new(PlanFailure {
                    code: TaskErrorCode::InvalidPlan,
                    step_id: blocked.first().cloned(),
                    message,
                    snapshot,
                })));
            }

            let mut handles = Vec::with_capacity(ready.len());
            for id in ready {
                runtime.mark_running(&id);
                let step = steps.get(&id).expect("ready step exists");
                handles.push((
                    id.clone(),
                    spawn_step(
                        Arc::clone(&runtime.inner),
                        id,
                        Arc::clone(&step.action),
                        step.max_retries,
                        task.clone(),
                    ),
                ));
            }

            for (id, handle) in handles {
                if handle.join().is_err() {
                    runtime.mark_failed(
                        &id,
                        TaskError::new(TaskErrorCode::Interrupted, "step worker panicked"),
                    );
                }
            }

            let completed = runtime
                .statuses()
                .values()
                .filter(|status| **status == StepStatus::Completed)
                .count();
            progress(completed as u64, steps.len() as u64);
        }
    }
}

/// Execute a dependent chain while retaining the operation's file counters.
/// The state owns any live transaction and drops it on failure or cancellation.
pub(crate) fn run_tracked<T: Send + 'static>(
    name: &str,
    stages: Vec<(&'static str, InstallStepKind)>,
    task: &TaskContext,
    initial: T,
    action: impl Fn(&mut T, InstallStepKind, &TaskContext) -> Result<()> + Send + Sync + 'static,
) -> Result<T> {
    use crate::task::{RuntimeStep, TaskCancelled, task_failure};
    use std::time::Instant;
    task.update_runtime_steps(|steps| {
        *steps = stages
            .iter()
            .map(|(id, _)| RuntimeStep {
                id: (*id).into(),
                status: StepStatus::Pending,
                elapsed_ms: 0,
            })
            .collect();
    });
    // Keep the original typed cause for the caller's retry and cancellation policy.
    let state = Arc::new(Mutex::new((initial, None)));
    let action = Arc::new(action);
    let mut plan = InstallPlan::new(name);
    let mut previous = None::<&str>;
    for (index, (id, kind)) in stages.into_iter().enumerate() {
        let shared = state.clone();
        let action = action.clone();
        plan = plan.add_step(InstallStep::new(id, kind, previous, move |step| {
            let task = step.task();
            let start = Instant::now();
            task.update_runtime_steps(|steps| steps[index].status = StepStatus::Running);
            let mut state = shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let result = action(&mut state.0, kind, task);
            task.update_runtime_steps(|steps| {
                let step = &mut steps[index];
                step.elapsed_ms = start.elapsed().as_millis() as u64;
                step.status = if result.as_ref().is_err_and(is_cancelled_error) {
                    StepStatus::Cancelled
                } else if result.is_ok() {
                    StepStatus::Completed
                } else {
                    StepStatus::Failed
                };
            });
            result.map_err(|err| {
                let failure = task_failure(classify_task_error(&err), format!("{err:#}"));
                state.1 = Some(err);
                failure
            })
        }));
        previous = Some(id);
    }
    // Asset/library counters are file counts. The plan has its own runtimeSteps
    // display and must not overwrite file counts on failure or cancellation.
    let result = plan.run_with_progress(task, |_, _| {});
    let mut state = Arc::into_inner(state)
        .expect("all step workers joined")
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Err(error) = result {
        let snapshot = match &error {
            PlanError::Execution(f) => &f.snapshot,
            PlanError::Cancelled(snapshot) => snapshot,
            _ => return Err(error.into()),
        };
        task.update_runtime_steps(|steps| {
            for step in steps {
                if let Some(final_step) = snapshot.steps.iter().find(|s| s.id == step.id) {
                    step.status = final_step.status;
                }
            }
        });
        if matches!(error, PlanError::Cancelled(_)) {
            return Err(TaskCancelled.into());
        }
        if let Some(cause) = state.1.take() {
            return Err(cause);
        }
        return Err(error.into());
    }
    Ok(state.0)
}

fn validate_steps(steps: &[InstallStep]) -> Result<(), PlanError> {
    if steps.is_empty() {
        return Err(PlanError::InvalidPlan(
            "the plan must contain at least one step".to_string(),
        ));
    }

    let ids = steps
        .iter()
        .map(|step| step.id.as_str())
        .collect::<HashSet<_>>();
    if ids.len() != steps.len() {
        return Err(PlanError::InvalidPlan(
            "step ids must be unique".to_string(),
        ));
    }
    for step in steps {
        validate_step_id(&step.id)?;
        let mut dependencies = HashSet::new();
        for dependency in &step.depends_on {
            if dependency == &step.id {
                return Err(PlanError::InvalidPlan(format!(
                    "step {} cannot depend on itself",
                    step.id
                )));
            }
            if !ids.contains(dependency.as_str()) {
                return Err(PlanError::InvalidPlan(format!(
                    "step {} depends on unknown step {}",
                    step.id, dependency
                )));
            }
            if !dependencies.insert(dependency) {
                return Err(PlanError::InvalidPlan(format!(
                    "step {} lists dependency {} more than once",
                    step.id, dependency
                )));
            }
        }
    }

    let mut incoming = steps
        .iter()
        .map(|step| (step.id.clone(), step.depends_on.len()))
        .collect::<HashMap<_, _>>();
    let mut dependants = HashMap::<String, Vec<String>>::new();
    for step in steps {
        for dependency in &step.depends_on {
            dependants
                .entry(dependency.clone())
                .or_default()
                .push(step.id.clone());
        }
    }
    let mut ready = incoming
        .iter()
        .filter(|(_, count)| **count == 0)
        .map(|(id, _)| id.clone())
        .collect::<VecDeque<_>>();
    let mut visited = 0_usize;
    while let Some(id) = ready.pop_front() {
        visited += 1;
        if let Some(children) = dependants.get(&id) {
            for child in children {
                if let Some(count) = incoming.get_mut(child) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        ready.push_back(child.clone());
                    }
                }
            }
        }
    }
    if visited != steps.len() {
        let mut cycle = incoming
            .into_iter()
            .filter(|(_, count)| *count > 0)
            .map(|(id, _)| id)
            .collect::<Vec<_>>();
        cycle.sort();
        return Err(PlanError::CyclicDependency(cycle));
    }
    Ok(())
}

fn validate_step_id(id: &str) -> Result<(), PlanError> {
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return Err(PlanError::InvalidPlan(format!(
            "step id is invalid: {id:?}"
        )));
    }
    Ok(())
}

struct RuntimeStep {
    depends_on: Vec<String>,
    max_retries: u32,
    action: StepAction,
}

struct StepRuntime {
    status: StepStatus,
    attempts: u32,
    progress: StepProgress,
    error: Option<TaskError>,
}

impl StepRuntime {
    fn new() -> Self {
        Self {
            status: StepStatus::Pending,
            attempts: 0,
            progress: StepProgress::default(),
            error: None,
        }
    }
}

struct PlanState {
    status: TaskStatus,
    steps: HashMap<String, StepRuntime>,
    order: Vec<String>,
    kinds: HashMap<String, InstallStepKind>,
    dependencies: HashMap<String, Vec<String>>,
    started_at_ms: u64,
    finished_at_ms: Option<u64>,
}

struct PlanRuntime {
    id: String,
    inner: Arc<PlanRuntimeInner>,
}

struct PlanRuntimeInner {
    state: Mutex<PlanState>,
}

impl PlanRuntime {
    fn new(id: &str, steps: &[InstallStep]) -> Self {
        let order = steps.iter().map(|step| step.id.clone()).collect();
        let kinds = steps
            .iter()
            .map(|step| (step.id.clone(), step.kind))
            .collect();
        let dependencies = steps
            .iter()
            .map(|step| (step.id.clone(), step.depends_on.clone()))
            .collect();
        let states = steps
            .iter()
            .map(|step| (step.id.clone(), StepRuntime::new()))
            .collect();
        Self {
            id: id.to_string(),
            inner: Arc::new(PlanRuntimeInner {
                state: Mutex::new(PlanState {
                    status: TaskStatus::Running,
                    steps: states,
                    order,
                    kinds,
                    dependencies,
                    started_at_ms: unix_millis(),
                    finished_at_ms: None,
                }),
            }),
        }
    }

    fn statuses(&self) -> HashMap<String, StepStatus> {
        self.lock()
            .steps
            .iter()
            .map(|(id, state)| (id.clone(), state.status))
            .collect()
    }

    fn mark_running(&self, id: &str) {
        let mut state = self.lock();
        if let Some(step) = state.steps.get_mut(id) {
            step.status = StepStatus::Running;
            step.attempts = step.attempts.saturating_add(1);
            step.error = None;
        }
    }

    fn mark_failed(&self, id: &str, error: TaskError) {
        let mut state = self.lock();
        if let Some(step) = state.steps.get_mut(id) {
            step.status = StepStatus::Failed;
            step.error = Some(error);
        }
    }

    fn mark_skipped(&self, id: &str) {
        let mut state = self.lock();
        if let Some(step) = state.steps.get_mut(id) {
            step.status = StepStatus::Skipped;
            step.error = Some(TaskError::new(
                TaskErrorCode::DependencyFailed,
                "a dependency did not complete",
            ));
        }
    }

    fn skip_blocked_steps(&self, statuses: &HashMap<String, StepStatus>) {
        let dependencies = self.lock().dependencies.clone();
        let mut statuses = statuses.clone();
        loop {
            let blocked = statuses
                .iter()
                .filter_map(|(id, status)| {
                    if *status != StepStatus::Pending {
                        return None;
                    }
                    dependencies
                        .get(id)?
                        .iter()
                        .any(|dependency| {
                            matches!(
                                statuses.get(dependency),
                                Some(
                                    StepStatus::Failed
                                        | StepStatus::Cancelled
                                        | StepStatus::Skipped
                                )
                            )
                        })
                        .then(|| id.clone())
                })
                .collect::<Vec<_>>();
            if blocked.is_empty() {
                break;
            }
            for id in blocked {
                self.mark_skipped(&id);
                statuses.insert(id, StepStatus::Skipped);
            }
        }
    }

    fn cancel_all(&self, progress: &impl Fn(u64, u64)) {
        let mut state = self.lock();
        for step in state.steps.values_mut() {
            if !step.status.is_terminal() {
                step.status = StepStatus::Cancelled;
                step.error = Some(TaskError::new(
                    TaskErrorCode::Cancelled,
                    "install plan was cancelled",
                ));
            }
        }
        state.status = TaskStatus::Cancelled;
        state.finished_at_ms = Some(unix_millis());
        let completed = state
            .steps
            .values()
            .filter(|step| step.status == StepStatus::Completed)
            .count();
        let total = state.steps.len();
        drop(state);
        progress(completed as u64, total as u64);
    }

    fn finish(&self, status: TaskStatus) {
        let mut state = self.lock();
        state.status = status;
        if state.finished_at_ms.is_none() {
            state.finished_at_ms = Some(unix_millis());
        }
    }

    fn step_error(&self, id: &str) -> Option<TaskError> {
        self.lock().steps.get(id)?.error.clone()
    }

    fn snapshot(&self) -> InstallPlanSnapshot {
        let state = self.lock();
        let steps = state
            .order
            .iter()
            .filter_map(|id| {
                let runtime = state.steps.get(id)?;
                Some(StepSnapshot {
                    id: id.clone(),
                    kind: *state.kinds.get(id)?,
                    depends_on: state.dependencies.get(id).cloned().unwrap_or_default(),
                    status: runtime.status,
                    attempts: runtime.attempts,
                    progress: runtime.progress.clone(),
                    error: runtime.error.clone(),
                })
            })
            .collect::<Vec<_>>();
        InstallPlanSnapshot {
            id: self.id.clone(),
            status: state.status,
            completed_steps: steps
                .iter()
                .filter(|step| step.status == StepStatus::Completed)
                .count(),
            total_steps: steps.len(),
            steps,
            started_at_ms: state.started_at_ms,
            finished_at_ms: state.finished_at_ms,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PlanState> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[derive(Clone)]
pub struct StepContext {
    runtime: Arc<PlanRuntimeInner>,
    id: String,
    task: TaskContext,
}

impl StepContext {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn task(&self) -> &TaskContext {
        &self.task
    }

    pub fn check_cancelled(&self) -> Result<()> {
        self.task.check_cancelled()
    }

    pub fn set_message(&self, message: impl Into<String>) {
        let mut state = self
            .runtime
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(step) = state.steps.get_mut(&self.id) {
            if step.status.is_terminal() {
                return;
            }
            step.progress.message = Some(message.into());
        }
    }

    pub fn set_progress(&self, completed_units: u64, total_units: u64) {
        let mut state = self
            .runtime
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(step) = state.steps.get_mut(&self.id) {
            if step.status.is_terminal() {
                return;
            }
            step.progress.completed_units = completed_units;
            step.progress.total_units = total_units;
            step.progress.percent = percent(completed_units, total_units);
        }
    }

    pub fn set_bytes(&self, completed_bytes: u64, total_bytes: u64) {
        let mut state = self
            .runtime
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(step) = state.steps.get_mut(&self.id) {
            if step.status.is_terminal() {
                return;
            }
            step.progress.completed_bytes = completed_bytes;
            step.progress.total_bytes = total_bytes;
            if step.progress.total_units == 0 {
                step.progress.percent = percent(completed_bytes, total_bytes);
            }
        }
    }

    pub fn add_bytes(&self, bytes: u64, total_bytes: u64) {
        let mut state = self
            .runtime
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(step) = state.steps.get_mut(&self.id) {
            if step.status.is_terminal() {
                return;
            }
            step.progress.completed_bytes = step.progress.completed_bytes.saturating_add(bytes);
            step.progress.total_bytes = total_bytes;
            if step.progress.total_units == 0 {
                step.progress.percent = percent(step.progress.completed_bytes, total_bytes);
            }
        }
    }
}

fn spawn_step(
    runtime: Arc<PlanRuntimeInner>,
    id: String,
    action: StepAction,
    max_retries: u32,
    task: TaskContext,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let context = StepContext {
            runtime: Arc::clone(&runtime),
            id: id.clone(),
            task: task.clone(),
        };
        let attempts = max_retries.saturating_add(1);
        for attempt in 1..=attempts {
            if task.cancel_requested() {
                mark_runtime_cancelled(&runtime, &id);
                return;
            }
            mark_runtime_attempt(&runtime, &id, attempt);
            let result = action(&context);
            match result {
                Ok(()) => {
                    mark_runtime_completed(&runtime, &id);
                    return;
                }
                Err(error) if is_cancelled_error(&error) => {
                    mark_runtime_cancelled(&runtime, &id);
                    return;
                }
                Err(error) if attempt < attempts => {
                    if let Some(step) = runtime
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .steps
                        .get_mut(&id)
                    {
                        step.error =
                            Some(TaskError::new(TaskErrorCode::Other, format!("{error:#}")));
                    }
                    thread::sleep(Duration::from_millis(50_u64.saturating_mul(attempt as u64)));
                }
                Err(error) => {
                    let code = classify_task_error(&error);
                    mark_runtime_failed(&runtime, &id, TaskError::new(code, format!("{error:#}")));
                    return;
                }
            }
        }
    })
}

fn mark_runtime_attempt(runtime: &Arc<PlanRuntimeInner>, id: &str, attempt: u32) {
    if let Some(step) = runtime
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .steps
        .get_mut(id)
    {
        step.attempts = attempt;
    }
}

fn mark_runtime_completed(runtime: &Arc<PlanRuntimeInner>, id: &str) {
    if let Some(step) = runtime
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .steps
        .get_mut(id)
    {
        step.status = StepStatus::Completed;
        step.progress.percent = 100.0;
        step.error = None;
    }
}

fn mark_runtime_failed(runtime: &Arc<PlanRuntimeInner>, id: &str, error: TaskError) {
    if let Some(step) = runtime
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .steps
        .get_mut(id)
    {
        step.status = StepStatus::Failed;
        step.error = Some(error);
    }
}

fn mark_runtime_cancelled(runtime: &Arc<PlanRuntimeInner>, id: &str) {
    if let Some(step) = runtime
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .steps
        .get_mut(id)
    {
        step.status = StepStatus::Cancelled;
        step.error = Some(TaskError::new(
            TaskErrorCode::Cancelled,
            "install step was cancelled",
        ));
    }
}

fn percent(completed: u64, total: u64) -> f32 {
    if total == 0 {
        return 0.0;
    }
    ((completed as f64 / total as f64) * 100.0).clamp(0.0, 100.0) as f32
}

fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{
        InstallPlan, InstallStep, InstallStepKind, MAX_PARALLEL_STEPS, PlanError, StepStatus,
    };
    use crate::task::{TaskContext, TaskRegistry};
    use std::sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    use std::thread;
    use std::time::Duration;

    type ParallelState = Arc<(Mutex<usize>, Condvar)>;

    fn parallel_action(
        state: ParallelState,
    ) -> impl Fn(&super::StepContext) -> anyhow::Result<()> + Send + Sync + 'static {
        move |_| {
            let (lock, condvar) = &*state;
            let mut active = lock.lock().unwrap();
            *active += 1;
            condvar.notify_all();
            let started = std::time::Instant::now();
            while *active < 2 {
                let remaining = Duration::from_secs(1)
                    .checked_sub(started.elapsed())
                    .unwrap_or_default();
                if remaining.is_zero() {
                    anyhow::bail!("steps did not run in parallel");
                }
                let (next, timeout) = condvar.wait_timeout(active, remaining).unwrap();
                active = next;
                if timeout.timed_out() && *active < 2 {
                    anyhow::bail!("steps did not run in parallel");
                }
            }
            Ok(())
        }
    }

    fn context() -> (crate::task::TaskRun, TaskContext) {
        let registry = TaskRegistry::default();
        let run = registry.start("plan-test");
        let context = run.context();
        (run, context)
    }

    #[test]
    fn preserves_classified_io_failure_codes() {
        let (run, context) = context();
        let plan = InstallPlan::new("classification").add_step(InstallStep::new(
            "download",
            InstallStepKind::Download,
            std::iter::empty::<String>(),
            |_| {
                Err(anyhow::Error::new(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "request timed out",
                )))
            },
        ));

        let error = plan.run(&context).unwrap_err();
        match error {
            PlanError::Execution(failure) => {
                assert_eq!(failure.code, crate::task::TaskErrorCode::Timeout);
            }
            other => panic!("unexpected plan error: {other}"),
        }
        run.complete();
    }

    #[test]
    fn rejects_unknown_dependencies() {
        let plan = InstallPlan::new("invalid").add_step(InstallStep::new(
            "download",
            InstallStepKind::Download,
            ["detect"],
            |_| Ok(()),
        ));
        let error = plan.validate().expect_err("unknown dependency must fail");
        assert!(matches!(error, PlanError::InvalidPlan(_)));
    }

    #[test]
    fn rejects_cycles() {
        let plan = InstallPlan::new("cycle")
            .add_step(InstallStep::new(
                "a",
                InstallStepKind::Detect,
                ["b"],
                |_| Ok(()),
            ))
            .add_step(InstallStep::new("b", InstallStepKind::Apply, ["a"], |_| {
                Ok(())
            }));
        let error = plan.validate().expect_err("cycle must fail");
        assert!(matches!(error, PlanError::CyclicDependency(_)));
    }

    #[test]
    fn dependency_failure_skips_downstream_steps() {
        let (run, context) = context();
        let executed = Arc::new(AtomicUsize::new(0));
        let after_apply = Arc::clone(&executed);
        let after_commit = Arc::clone(&executed);
        let plan = InstallPlan::new("dependency-failure")
            .add_step(InstallStep::new(
                "detect",
                InstallStepKind::Detect,
                Vec::<String>::new(),
                |_| anyhow::bail!("detect failed"),
            ))
            .add_step(InstallStep::new(
                "apply",
                InstallStepKind::Apply,
                ["detect"],
                move |_| {
                    after_apply.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
            ))
            .add_step(InstallStep::new(
                "commit",
                InstallStepKind::Commit,
                ["apply"],
                move |_| {
                    after_commit.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
            ));
        let error = plan.run(&context).expect_err("plan must fail");
        match error {
            PlanError::Execution(failure) => {
                assert_eq!(failure.step_id.as_deref(), Some("detect"));
                for id in ["apply", "commit"] {
                    let skipped = failure
                        .snapshot
                        .steps
                        .iter()
                        .find(|step| step.id == id)
                        .expect("downstream step");
                    assert_eq!(skipped.status, StepStatus::Skipped, "{id} must be skipped");
                }
            }
            other => panic!("unexpected plan error: {other}"),
        }
        assert_eq!(executed.load(Ordering::SeqCst), 0);
        run.fail(crate::task::TaskErrorCode::Other, "plan failed");
    }

    #[test]
    fn cancellation_stops_the_plan() {
        let (run, context) = context();
        run.task().cancel();
        let executed = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&executed);
        let plan = InstallPlan::new("cancel").add_step(InstallStep::new(
            "apply",
            InstallStepKind::Apply,
            Vec::<String>::new(),
            move |_| {
                count.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        ));
        let error = plan.run(&context).expect_err("plan must cancel");
        assert!(matches!(error, PlanError::Cancelled(_)));
        assert_eq!(executed.load(Ordering::SeqCst), 0);
        run.cancelled();
    }

    #[test]
    fn completion_wins_when_cancellation_arrives_during_commit() {
        let (run, context) = context();
        let handle = run.task().clone();
        let handle_for_commit = handle.clone();
        let plan = InstallPlan::new("cancel-after-commit").add_step(InstallStep::new(
            "commit",
            InstallStepKind::Commit,
            Vec::<String>::new(),
            move |_| {
                handle_for_commit.cancel();
                Ok(())
            },
        ));

        let snapshot = plan
            .run(&context)
            .expect("a completed commit must not be reported as cancelled");
        assert_eq!(snapshot.status, crate::task::TaskStatus::Completed);
        run.complete();
        assert_eq!(handle.snapshot().status, crate::task::TaskStatus::Completed);
    }

    #[test]
    fn independent_steps_run_in_parallel() {
        let (run, context) = context();
        let state: ParallelState = Arc::new((Mutex::new(0_usize), Condvar::new()));
        let plan = InstallPlan::new("parallel")
            .add_step(InstallStep::new(
                "download-a",
                InstallStepKind::Download,
                Vec::<String>::new(),
                parallel_action(Arc::clone(&state)),
            ))
            .add_step(InstallStep::new(
                "download-b",
                InstallStepKind::Download,
                Vec::<String>::new(),
                parallel_action(state),
            ));
        let snapshot = plan.run(&context).expect("parallel plan should succeed");
        assert_eq!(snapshot.status, crate::task::TaskStatus::Completed);
        assert_eq!(snapshot.completed_steps, 2);
        run.complete();
    }

    #[test]
    fn parallel_failure_keeps_successful_step_progress() {
        let (run, context) = context();
        let plan = InstallPlan::new("parallel-failure-progress")
            .add_step(InstallStep::new(
                "slow-success",
                InstallStepKind::Apply,
                Vec::<String>::new(),
                |_| {
                    thread::sleep(Duration::from_millis(30));
                    Ok(())
                },
            ))
            .add_step(InstallStep::new(
                "fast-failure",
                InstallStepKind::Apply,
                Vec::<String>::new(),
                |_| {
                    thread::sleep(Duration::from_millis(5));
                    anyhow::bail!("fast failure")
                },
            ));

        let error = plan.run(&context).expect_err("plan must fail");
        assert!(matches!(error, PlanError::Execution(_)));
        let snapshot = run.task().snapshot();
        assert_eq!(snapshot.completed_steps, 1);
        assert_eq!(snapshot.total_steps, 2);
        run.fail(crate::task::TaskErrorCode::Other, "plan failed");
    }

    #[test]
    fn independent_step_concurrency_is_bounded() {
        let (run, context) = context();
        let active = Arc::new(AtomicUsize::new(0));
        let maximum = Arc::new(AtomicUsize::new(0));
        let mut plan = InstallPlan::new("bounded-parallel");
        for index in 0..(MAX_PARALLEL_STEPS * 3) {
            let active = Arc::clone(&active);
            let maximum = Arc::clone(&maximum);
            plan = plan.add_step(InstallStep::new(
                format!("step-{index:02}"),
                InstallStepKind::Download,
                Vec::<String>::new(),
                move |_| {
                    let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                    maximum.fetch_max(current, Ordering::SeqCst);
                    thread::sleep(Duration::from_millis(5));
                    active.fetch_sub(1, Ordering::SeqCst);
                    Ok(())
                },
            ));
        }

        let snapshot = plan.run(&context).expect("bounded plan should succeed");
        assert_eq!(snapshot.status, crate::task::TaskStatus::Completed);
        assert!(maximum.load(Ordering::SeqCst) <= MAX_PARALLEL_STEPS);
        assert!(maximum.load(Ordering::SeqCst) > 1);
        run.complete();
    }

    #[test]
    fn retries_failed_steps_before_succeeding() {
        let (run, context) = context();
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&attempts);
        let plan = InstallPlan::new("retry").add_step(
            InstallStep::new(
                "download",
                InstallStepKind::Download,
                Vec::<String>::new(),
                move |context| {
                    context.set_message("attempting");
                    let attempt = counter.fetch_add(1, Ordering::SeqCst) + 1;
                    if attempt < 3 {
                        anyhow::bail!("temporary failure");
                    }
                    Ok(())
                },
            )
            .with_retries(3),
        );
        let snapshot = plan.run(&context).expect("retry should succeed");
        assert_eq!(snapshot.steps[0].attempts, 3);
        run.complete();
    }

    #[test]
    fn step_progress_is_recorded() {
        let (run, context) = context();
        let plan = InstallPlan::new("progress").add_step(InstallStep::new(
            "download",
            InstallStepKind::Download,
            Vec::<String>::new(),
            |context| {
                context.set_progress(1, 4);
                context.set_bytes(50, 100);
                Ok(())
            },
        ));
        let snapshot = plan.run(&context).expect("plan should succeed");
        assert_eq!(snapshot.steps[0].progress.completed_units, 1);
        assert_eq!(snapshot.steps[0].progress.completed_bytes, 50);
        assert!((snapshot.steps[0].progress.percent - 100.0).abs() < f32::EPSILON);
        run.complete();
    }

    #[test]
    fn threads_do_not_leak_on_generic_failure() {
        let (run, context) = context();
        let plan = InstallPlan::new("cleanup").add_step(InstallStep::new(
            "apply",
            InstallStepKind::Apply,
            Vec::<String>::new(),
            |_| anyhow::bail!("nope"),
        ));
        let error = plan.run(&context).expect_err("must fail");
        assert!(matches!(error, PlanError::Execution(_)));
        run.fail(crate::task::TaskErrorCode::Other, "failed");
        thread::sleep(Duration::from_millis(1));
    }
}
