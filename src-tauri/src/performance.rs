pub(crate) mod experiment;
use crate::{
    AppState, BusyGuard,
    instances::{ActiveInstance, atomic_write_file},
};
use anyhow::{Context, Result, ensure};
use launcher_core::{
    paths::{
        is_link_or_reparse, safe_absolute_directory, safe_destination_for_inspection,
        safe_directory,
    },
    transaction::{ExpectedPath, FileTransaction},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Read,
    path::Path,
    process::Child,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const PROFILE: &str = ".mossbridge/performance.json";
const HISTORY: &str = ".mossbridge/performance-history.json";
const LEGACY: &str = ".mossbridge/performance-last.json";
const MAX_SESSIONS: usize = 8;
const SAMPLE: &str = "moss-client-performance.json";
const OPTIONS: &str = "options.txt";
const KEYS: [&str; 6] = [
    "renderDistance",
    "simulationDistance",
    "maxFps",
    "graphicsMode",
    "particles",
    "entityShadows",
];
const LIMIT: u64 = 4 * 1024 * 1024;

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Plan {
    mode: String,
    graphics: bool,
    render: u8,
    simulation: u8,
    fps: u16,
    fancy: bool,
    particles: u8,
    shadows: bool,
    memory: bool,
    g1: bool,
    record: bool,
    adaptive: bool,
    background: bool,
}

impl Plan {
    fn validate(&self) -> Result<()> {
        ensure!(
            matches!(
                self.mode.as_str(),
                "eco" | "balanced" | "speed" | "quality" | "custom"
            ) && (2..=32).contains(&self.render)
                && (5..=32).contains(&self.simulation)
                && (30..=260).contains(&self.fps)
                && self.fps.is_multiple_of(10)
                && self.particles <= 2,
            "性能方案参数不在允许范围内"
        );
        Ok(())
    }
    fn values(&self) -> Values {
        [
            self.render.to_string(),
            self.simulation.to_string(),
            self.fps.to_string(),
            u8::from(self.fancy).to_string(),
            self.particles.to_string(),
            self.shadows.to_string(),
        ]
        .map(Some)
    }
}

type Values = [Option<String>; 6];

#[derive(Serialize, Deserialize)]
struct Saved {
    plan: Plan,
    original: Values,
    existed: bool,
}

fn read(root: &Path, name: &str, limit: u64) -> Result<Option<Vec<u8>>> {
    let path = safe_destination_for_inspection(root, name)?;
    let meta = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        meta.is_file() && !is_link_or_reparse(&meta) && meta.len() <= limit,
        "拒绝读取异常或过大的 {name}"
    );
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(limit + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= limit, "{name} 文件过大");
    Ok(Some(bytes))
}

fn decode(bytes: Option<&[u8]>) -> Result<Option<Saved>> {
    let Some(data) = bytes else { return Ok(None) };
    let profile: Saved = serde_json::from_slice(data).context("性能备份无法解析，已保留原文件")?;
    profile.plan.validate()?;
    for value in profile.original.iter().flatten() {
        ensure!(
            value.len() <= 128 && !value.contains(['\r', '\n', '\0']),
            "无效的备份字段"
        );
    }
    Ok(Some(profile))
}

pub(crate) fn values(text: &str) -> Result<Values> {
    let mut found: Values = Default::default();
    for line in text.lines() {
        if let Some((key, value)) = line.split_once(':')
            && let Some(k) = KEYS.iter().position(|item| *item == key)
        {
            ensure!(
                found[k].is_none() && value.len() <= 128 && !value.contains(['\r', '\0']),
                "游戏选项 {key} 存在重复或异常值，请先检查 options.txt"
            );
            found[k] = Some(value.to_string());
        }
    }
    Ok(found)
}

pub(crate) fn replace_options(text: &str, next: &Values) -> String {
    let nl = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut out = String::new();
    let mut used = [false; 6];
    for line in text.split_inclusive('\n') {
        if let Some((key, _)) = line.split_once(':')
            && let Some(k) = KEYS.iter().position(|item| *item == key)
        {
            used[k] = true;
            if let Some(value) = &next[k] {
                out.push_str(&format!("{key}:{value}"));
                if line.ends_with('\n') {
                    out.push_str(nl);
                }
            }
        } else {
            out.push_str(line);
        }
    }
    for (k, value) in next.iter().enumerate() {
        if !used[k]
            && let Some(v) = value
        {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push_str(nl);
            }
            out.push_str(&format!("{}:{v}{nl}", KEYS[k]));
        }
    }
    out
}

struct Files {
    options: Option<Vec<u8>>,
    saved: Option<Vec<u8>>,
}

impl Files {
    fn load(root: &Path) -> Result<Self> {
        Ok(Self {
            options: read(root, OPTIONS, LIMIT)?,
            saved: read(root, PROFILE, 16384)?,
        })
    }
    fn text(&self) -> Result<&str> {
        Ok(std::str::from_utf8(
            self.options.as_deref().unwrap_or_default(),
        )?)
    }
    fn token(&self) -> String {
        let mut hash = Sha256::new();
        for item in [&self.options, &self.saved] {
            hash.update(
                item.as_ref()
                    .map_or(u64::MAX, |b| b.len() as u64)
                    .to_le_bytes(),
            );
            if let Some(bytes) = item {
                hash.update(bytes);
            }
        }
        hex::encode(hash.finalize())
    }
}

fn expected(data: Option<&[u8]>) -> ExpectedPath {
    data.map_or(ExpectedPath::Absent, |v| {
        ExpectedPath::FileSha256(hex::encode(Sha256::digest(v)))
    })
}

fn apply(root: &Path, token: &str, plan: Option<Plan>) -> Result<()> {
    safe_absolute_directory(root)?;
    let mut tx = FileTransaction::new(root, "performance")?;
    let files = Files::load(root)?;
    ensure!(
        files.token() == token,
        "设置已被游戏或其他程序修改，请刷新方案后再试"
    );
    let old = decode(files.saved.as_deref())?;
    let current = values(files.text()?)?;
    let was_graphics = old.as_ref().is_some_and(|p| p.plan.graphics);
    let write_options = was_graphics || plan.as_ref().is_some_and(|p| p.graphics);
    let (updated, profile, keep) = if let Some(plan) = plan {
        plan.validate()?;
        let previous = old.filter(|p| p.plan.graphics);
        let updated = if plan.graphics {
            replace_options(files.text()?, &plan.values())
        } else if let Some(saved) = &previous {
            replace_options(files.text()?, &saved.original)
        } else {
            String::new()
        };
        let saved = Saved {
            plan,
            existed: previous
                .as_ref()
                .map_or(files.options.is_some(), |o| o.existed),
            original: previous.map_or(current, |o| o.original),
        };
        let keep = saved.existed || saved.plan.graphics;
        (updated, Some(serde_json::to_vec(&saved)?), keep)
    } else {
        let old = old.context("没有可恢复的性能设置")?;
        (
            replace_options(files.text()?, &old.original),
            None,
            old.existed,
        )
    };
    ensure!(updated.len() as u64 <= LIMIT, "更新后的设置文件过大");
    safe_directory(root, ".mossbridge")?;
    let options = root.join(OPTIONS);
    let record = root.join(PROFILE);
    tx.prepare_path_verified(&record, expected(files.saved.as_deref()))?;
    if write_options {
        tx.prepare_path_verified(&options, expected(files.options.as_deref()))?;
    }
    if let Some(bytes) = profile {
        atomic_write_file(&record, &bytes)?;
    }
    if write_options && (keep || !updated.is_empty()) {
        atomic_write_file(&options, updated.as_bytes())?;
    }
    tx.commit()
}

#[derive(Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct GameSample {
    #[serde(default)]
    scene: String,
    #[serde(default)]
    configured_distance: u32,
    #[serde(default)]
    trial_distance: u32,
    updated_at: u64,
    interval_ms: u64,
    fps: f64,
    low: f64,
    heap_mb: u32,
    max_heap_mb: u32,
    gc_ms: u64,
    entities: u32,
    chunks: u32,
    distance: u32,
    gpu: String,
    #[serde(default)]
    summary: Option<Summary>,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct Summary {
    windows: u32,
    active_ms: u64,
    fps: f64,
    low: f64,
    p99: f64,
    stalls: u32,
    worst_ms: f64,
    worst_at: u32,
    worst_chunks: u32,
    worst_entities: u32,
    gc_ms: u64,
    peak_heap: u32,
    pressure: u32,
    slow: u32,
    cpu_hot: u32,
    gpu_hot: u32,
    cpu_windows: u32,
    gpu_windows: u32,
    chunk_spikes: u32,
    reductions: u32,
    recoveries: u32,
    title_ms: u64,
    mods: Vec<String>,
}

impl Summary {
    fn valid(&self) -> bool {
        self.windows > 0
            && self.active_ms >= u64::from(self.windows) * 10000
            && (1..=self.windows).contains(&self.worst_at)
            && self.cpu_hot <= self.cpu_windows
            && self.gpu_hot <= self.gpu_windows
            && [
                self.pressure,
                self.slow,
                self.cpu_windows,
                self.gpu_windows,
                self.chunk_spikes,
            ]
            .into_iter()
            .all(|n| n <= self.windows)
            && [self.fps, self.low, self.p99, self.worst_ms]
                .into_iter()
                .all(|x| x.is_finite() && x >= 0.)
            && self.mods.len() <= 512
            && self
                .mods
                .iter()
                .all(|m| m.len() <= 128 && !m.contains(char::is_control))
    }
}

#[derive(Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct Session {
    #[serde(default)]
    clean: bool,
    #[serde(default)]
    environment: String,
    #[serde(default)]
    scope: String,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    adaptive: bool,
    ended_at: u64,
    duration: u64,
    heap_limit: u32,
    cpu_seconds: Option<f64>,
    peak_mb: Option<u64>,
    sample: Option<GameSample>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn scope(i: &ActiveInstance) -> String {
    let loader = i
        .loader
        .as_ref()
        .map(|l| format!("{:?}-{}", l.kind, l.version))
        .unwrap_or_default();
    format!(
        "{}:{}:{loader}",
        i.id,
        i.minecraft_version.as_deref().unwrap_or_default()
    )
}

fn history(root: &Path) -> Vec<Session> {
    let mut entries: Vec<Session> =
        if let Some(bytes) = read(root, HISTORY, 1024 * 1024).ok().flatten() {
            serde_json::from_slice(&bytes).unwrap_or_default()
        } else {
            read(root, LEGACY, 8192)
                .ok()
                .flatten()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .into_iter()
                .collect()
        };
    entries.retain(|entry| {
        entry.sample.as_ref().is_none_or(|s| {
            s.gpu.len() <= 256
                && s.fps >= 0.
                && s.low >= 0.
                && s.interval_ms > 0
                && s.summary.as_ref().is_none_or(Summary::valid)
        })
    });
    entries.truncate(MAX_SESSIONS);
    entries
}

fn save_session(root: &Path, session: Session) -> Result<()> {
    let mut entries = history(root);
    entries.insert(0, session);
    entries.truncate(MAX_SESSIONS);
    let bytes = serde_json::to_vec(&entries)?;
    ensure!(bytes.len() <= 1024 * 1024, "游戏历史过大");
    let dir = safe_directory(root, ".mossbridge")?;
    atomic_write_file(&dir.join("performance-history.json"), &bytes)
}

fn recommended(total: u64, available: u64, mods: usize, previous: &[Session]) -> u32 {
    let base = match mods {
        0..=9 => 3072,
        10..=59 => 4096,
        60..=149 => 5120,
        150..=299 => 6144,
        _ => 8192,
    };
    // Require repeated heap and GC pressure across runs with matching mod sets.
    let mut samples = previous
        .iter()
        .filter_map(|session| {
            let sample = session.sample.as_ref()?;
            let summary = sample.summary.as_ref()?;
            (summary.windows >= 3).then_some((sample, summary))
        })
        .take(3)
        .peekable();
    let latest = samples.peek().map(|(_, summary)| &summary.mods);
    let high = samples
        .filter(|(s, summary)| {
            latest == Some(&summary.mods)
                && s.max_heap_mb >= base
                && summary.pressure >= summary.windows.div_ceil(3)
        })
        .count();
    let extra = if high >= 2 { 1024 } else { 0 };
    let ceiling = (total / 2).min(available.saturating_sub(1536)).min(12288);
    (base + extra).min((ceiling / 512 * 512) as u32)
}

#[cfg(windows)]
fn hardware() -> (String, Vec<String>, Vec<Value>, Vec<Value>) {
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIFactory1,
    };
    use windows_sys::Win32::{
        Graphics::Gdi::{
            DEVMODEW, DISPLAY_DEVICE_ATTACHED_TO_DESKTOP, DISPLAY_DEVICE_MIRRORING_DRIVER,
            DISPLAY_DEVICE_PRIMARY_DEVICE, DISPLAY_DEVICEW, ENUM_CURRENT_SETTINGS,
            EnumDisplayDevicesW, EnumDisplaySettingsW,
        },
        System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW},
    };
    let mut cpu = [0u16; 256];
    let mut size = std::mem::size_of_val(&cpu) as u32;
    // SAFETY: all output buffers have the advertised byte size and input
    // strings are null terminated. No registry settings are changed.
    unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            windows_sys::w!("HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0"),
            windows_sys::w!("ProcessorNameString"),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            cpu.as_mut_ptr().cast(),
            &mut size,
        );
    }
    let mut adapters = vec![];
    let mut cards = vec![];
    let mut displays = vec![];
    // SAFETY: windows-rs owns the factory and each enumerated COM reference.
    // DXGI enumeration does not create a rendering device or a window.
    if let Ok(factory) = unsafe { CreateDXGIFactory1::<IDXGIFactory1>() } {
        for n in 0..32 {
            let Ok(adapter) = (unsafe { factory.EnumAdapters1(n) }) else {
                break;
            };
            let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
                continue;
            };
            if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                continue;
            }
            let name = String::from_utf16_lossy(&desc.Description)
                .trim_end_matches('\0')
                .trim()
                .to_string();
            if name.is_empty() {
                continue;
            }
            cards.push(json!({"name":name,"dedicated":desc.DedicatedVideoMemory/1048576,"shared":desc.SharedSystemMemory/1048576}));
            adapters.push(name);
        }
    }
    for n in 0..32 {
        let mut d = DISPLAY_DEVICEW {
            cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        if unsafe { EnumDisplayDevicesW(std::ptr::null(), n, &mut d, 0) } == 0 {
            break;
        }
        let name = String::from_utf16_lossy(&d.DeviceString)
            .trim_end_matches('\0')
            .trim()
            .to_string();
        if d.StateFlags & DISPLAY_DEVICE_MIRRORING_DRIVER != 0 {
            continue;
        }
        if d.StateFlags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP != 0 {
            let mut mode = DEVMODEW {
                dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            // SAFETY: display name is returned by EnumDisplayDevicesW and
            // mode is a correctly sized writable DEVMODEW.
            if unsafe {
                EnumDisplaySettingsW(d.DeviceName.as_ptr(), ENUM_CURRENT_SETTINGS, &mut mode)
            } != 0
            {
                displays.push(json!({"width":mode.dmPelsWidth,"height":mode.dmPelsHeight,
                    "hz":mode.dmDisplayFrequency,"primary":d.StateFlags & DISPLAY_DEVICE_PRIMARY_DEVICE!=0}));
            }
        }
        if cards.is_empty() && !name.is_empty() && !adapters.contains(&name) {
            adapters.push(name);
        }
    }
    (
        String::from_utf16_lossy(&cpu)
            .trim_end_matches('\0')
            .trim()
            .to_string(),
        adapters,
        cards,
        displays,
    )
}
#[cfg(not(windows))]
fn hardware() -> (String, Vec<String>, Vec<Value>, Vec<Value>) {
    Default::default()
}

fn overview(i: &ActiveInstance) -> Result<Value> {
    let files = Files::load(&i.game_root)?;
    let saved = decode(files.saved.as_deref())?;
    let current = values(files.text()?)?;
    let mods = launcher_core::mods::count_instance_mods(&i.game_root)?;
    let key = scope(i);
    let history: Vec<_> = history(&i.game_root)
        .into_iter()
        .filter(|s| s.scope.is_empty() || s.scope == key)
        .collect();
    let (cpu, gpus, cards, displays) = hardware();
    let experiment = experiment::status(i, &files, &history);
    let mem = crate::system_memory::read_system_memory();
    Ok(
        json!({"token":files.token(),"plan":saved.map(|s|s.plan),"values":current,"cpu":cpu,"gpus":gpus,
        "cards":cards,"displays":displays,"experiment":experiment,
        "threads":std::thread::available_parallelism().map_or(1,|n|n.get()),"mods":mods,
        "total":mem.map(|m|m.total_mb),"available":mem.map(|m|m.available_mb),
        "recommended":mem.map(|m|recommended(m.total_mb,m.available_mb,mods,&history)),
        "customJvm":!i.jvm_args.is_empty(),"last":history.first(),"history":history}),
    )
}

#[tauri::command]
pub async fn performance_overview(
    state: tauri::State<'_, AppState>,
    instance_id: String,
) -> Result<Value, String> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        state
            .instance_by_id(&instance_id)
            .and_then(|i| overview(&i))
            .map_err(|e| format!("{e:#}"))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn change_performance(
    state: tauri::State<'_, AppState>,
    instance_id: String,
    token: String,
    plan: Option<Plan>,
) -> Result<(), String> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || -> Result<()> {
        let _guard = BusyGuard::acquire(&state).context("请等待其他任务完成")?;
        ensure!(state.active_launch()?.is_none(), "请先正常退出游戏");
        let i = state.active_instance()?;
        ensure!(i.id == instance_id, "当前实例已切换");
        apply(&i.game_root, &token, plan)?;
        experiment::stop(&i)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| format!("{e:#}"))
}

#[derive(Default)]
pub struct Tuning {
    environment: String,
    trial: Option<experiment::Trial>,
    pub record: bool,
    pub note: Option<String>,
    heap: u32,
    mode: Option<String>,
    adaptive: bool,
}

fn tune_args(plan: &Plan, java: u32, args: &mut Vec<String>, target: Option<u32>) -> Tuning {
    let mut notes = Vec::new();
    let mut heap = args
        .iter()
        .find_map(|a| {
            a.strip_prefix("-Xmx")?
                .strip_suffix('M')?
                .parse::<u32>()
                .ok()
        })
        .unwrap_or(0);
    if plan.memory {
        if let Some(mb) = target.filter(|v| *v >= 1536)
            && args.iter().filter(|a| a.starts_with("-Xmx")).count() == 1
            && !args.iter().any(|a| {
                a.starts_with("-XX:MaxHeapSize") || (a.starts_with("-Xms") && a != "-Xms512M")
            })
            && let Some(xmx) = args.iter_mut().find(|a| a.starts_with("-Xmx"))
        {
            *xmx = format!("-Xmx{mb}M");
            heap = mb;
            notes.push(format!("堆上限 {mb} MiB"));
        } else {
            notes.push("可用内存不足或已有自定义堆参数，沿用实例设置".into());
        }
    }
    if plan.g1 {
        if java >= 17
            && !args
                .iter()
                .any(|s| s.contains("GC") || s.starts_with("-Xgcpolicy"))
        {
            args.push("-XX:+UseG1GC".into());
            notes.push("G1 GC".into());
        } else {
            notes.push("保留已有垃圾回收策略".into());
        }
    }
    for (enabled, name) in [
        (plan.record, "recordPerformance"),
        (plan.adaptive, "adaptiveDistance"),
        (plan.background, "backgroundFps"),
    ] {
        if enabled {
            args.push(format!("-Dmoss.{name}=true"));
        }
    }
    Tuning {
        record: plan.record,
        environment: String::new(),
        trial: None,
        mode: plan.graphics.then(|| plan.mode.clone()),
        adaptive: plan.adaptive,
        heap,
        note: (!notes.is_empty()).then(|| format!("性能优化 · {}", notes.join(" · "))),
    }
}

pub fn tune(i: &ActiveInstance, java: u32, args: &mut Vec<String>) -> Tuning {
    let saved = read(&i.game_root, PROFILE, 16384).and_then(|p| decode(p.as_deref()));
    let plan = match saved {
        Ok(Some(saved)) => saved.plan,
        Ok(None) => return Tuning::default(),
        Err(_) => {
            return Tuning {
                note: Some("性能配置异常，本次沿用实例启动参数".into()),
                ..Default::default()
            };
        }
    };
    let target = if plan.memory && i.jvm_args.is_empty() {
        crate::system_memory::read_system_memory().and_then(|m| {
            let mods = launcher_core::mods::count_instance_mods(&i.game_root).ok()?;
            let key = scope(i);
            let mut entries = history(&i.game_root);
            entries.retain(|s| s.scope == key);
            Some(recommended(m.total_mb, m.available_mb, mods, &entries))
        })
    } else {
        None
    };
    let mut plan = plan;
    if !i.jvm_args.is_empty() {
        plan.g1 = false;
    }
    let mut tuning = tune_args(&plan, java, args, target);
    if tuning.record {
        experiment::prepare(i, &mut tuning, args);
    }
    tuning
}

#[cfg(windows)]
fn process_stats(child: &Child) -> (Option<f64>, Option<u64>) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::{
        Foundation::FILETIME,
        System::{
            ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
            Threading::GetProcessTimes,
        },
    };
    let mut times = [FILETIME::default(); 4];
    let [start, end, kernel, user] = &mut times;
    let mut memory = PROCESS_MEMORY_COUNTERS {
        cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    let ticks = |v: &FILETIME| ((v.dwHighDateTime as u64) << 32) | v.dwLowDateTime as u64;
    // SAFETY: the child owns the process handle through wait and this call.
    unsafe {
        let cpu = (GetProcessTimes(child.as_raw_handle(), start, end, kernel, user) != 0)
            .then(|| (ticks(kernel) + ticks(user)) as f64 / 1e7);
        let peak = (GetProcessMemoryInfo(child.as_raw_handle(), &mut memory, memory.cb) != 0
            && memory.PeakWorkingSetSize > 0)
            .then_some((memory.PeakWorkingSetSize >> 20) as u64);
        (cpu, peak)
    }
}
#[cfg(not(windows))]
fn process_stats(_: &Child) -> (Option<f64>, Option<u64>) {
    (None, None)
}

pub fn finish(
    i: &ActiveInstance,
    child: &Child,
    elapsed: Duration,
    started: u64,
    tuning: &Tuning,
    clean: bool,
) {
    let root = &i.game_root;
    let ended_at = now();
    let (cpu_seconds, peak_mb) = process_stats(child);
    let sample = read(root, SAMPLE, 96 * 1024)
        .ok()
        .flatten()
        .and_then(|b| serde_json::from_slice::<GameSample>(&b).ok())
        .filter(|s| {
            s.updated_at > started / 1000
                && s.updated_at <= ended_at
                && s.max_heap_mb > 0
                && s.heap_mb <= s.max_heap_mb
                && s.gpu.len() <= 256
                && s.interval_ms > 0
                && s.fps >= 0.0
                && s.low >= 0.0
                && s.summary.as_ref().is_none_or(|summary| {
                    summary.valid()
                        && summary.active_ms <= elapsed.as_millis() as u64 + 2000
                        && summary.peak_heap <= s.max_heap_mb
                })
        });
    let session = Session {
        environment: tuning.environment.clone(),
        clean,
        scope: scope(i),
        mode: tuning.mode.clone(),
        adaptive: tuning.adaptive,
        ended_at,
        duration: elapsed.as_secs(),
        cpu_seconds,
        peak_mb,
        heap_limit: tuning.heap,
        sample,
    };
    if let Err(error) = experiment::observe(i, tuning, &session) {
        log::warn!("视距试验结果未保存: {error:#}");
    }
    if let Err(error) = save_session(root, session) {
        log::warn!("未能保存游戏性能摘要: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn balanced() -> Plan {
        Plan {
            mode: "balanced".into(),
            graphics: true,
            render: 12,
            simulation: 8,
            fps: 120,
            particles: 1,
            shadows: true,
            fancy: true,
            memory: true,
            g1: true,
            adaptive: false,
            background: false,
            record: true,
        }
    }
    #[test]
    fn restores_only_targeted_keys_across_multiple_tunings() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join(OPTIONS);
        fs::write(&path, "lang:en_us\r\nmaxFps:40\r\n").unwrap();
        let token = || Files::load(root).unwrap().token();
        let stale = token();
        apply(root, &stale, Some(balanced())).unwrap();
        assert!(apply(root, &stale, None).is_err());
        let mut plan = balanced();
        plan.render = 18;
        apply(root, &token(), Some(plan)).unwrap();
        let current = fs::read_to_string(&path).unwrap();
        assert!(current.contains("renderDistance:18"));
        fs::write(&path, current.replace("en_us", "zh_cn")).unwrap();
        apply(root, &token(), None).unwrap();
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            "lang:zh_cn\r\nmaxFps:40\r\n"
        );
        assert!(!root.join(PROFILE).exists());
    }
    #[test]
    fn missing_file_and_invalid_profile_are_safe() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let token = || Files::load(root).unwrap().token();
        let mut plan = balanced();
        plan.fps = 0;
        assert!(apply(root, &token(), Some(plan)).is_err());
        apply(root, &token(), Some(balanced())).unwrap();
        apply(root, &token(), None).unwrap();
        assert!(!root.join(OPTIONS).exists());
        assert!(values("maxFps:30\nmaxFps:50").is_err());
    }
    #[test]
    fn report_only_preserves_user_graphics_and_resets_previous_preset() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let token = || Files::load(root).unwrap().token();
        let path = root.join(OPTIONS);
        let mut plan = balanced();
        plan.graphics = false;
        apply(root, &token(), Some(plan.clone())).unwrap();
        assert!(!path.exists());
        fs::write(&path, "maxFps:90\n").unwrap();
        apply(root, &token(), Some(balanced())).unwrap();
        apply(root, &token(), Some(plan)).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "maxFps:90\n");
        fs::write(&path, "maxFps:100\n").unwrap();
        apply(root, &token(), None).unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), "maxFps:100\n");
    }
    #[test]
    fn session_history_migrates_legacy_and_bounds_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        safe_directory(root, ".mossbridge").unwrap();
        fs::write(
            root.join(LEGACY),
            br#"{"endedAt":1,"duration":20,"heapLimit":4096,"sample":null}"#,
        )
        .unwrap();
        for ended_at in 2..=12 {
            save_session(
                root,
                Session {
                    ended_at,
                    ..Default::default()
                },
            )
            .unwrap();
            let rows = history(root);
            assert_eq!(rows.len(), MAX_SESSIONS.min(ended_at as usize));
            assert_eq!(rows[0].ended_at, ended_at);
            assert_eq!(rows[1].ended_at, ended_at - 1);
        }
        let mut summary = Summary {
            windows: 1,
            active_ms: 10000,
            worst_at: 1,
            ..Default::default()
        };
        assert!(summary.valid());
        summary.cpu_hot = 1;
        assert!(!summary.valid());
        summary.cpu_windows = 1;
        summary.mods = vec![String::new(); 513];
        assert!(!summary.valid());
    }

    #[test]
    fn heap_recommendation_accounts_for_gc_pressure_and_available_memory() {
        let session = || Session {
            ended_at: 10,
            duration: 30,
            cpu_seconds: None,
            peak_mb: Some(10240),
            heap_limit: 4096,
            sample: Some(GameSample {
                interval_ms: 10000,
                heap_mb: 3700,
                max_heap_mb: 4096,
                gc_ms: 800,
                summary: Some(Summary {
                    windows: 3,
                    pressure: 2,
                    active_ms: 30000,
                    worst_at: 2,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(recommended(16384, 10000, 30, &[session()]), 4096);
        let mut entries = [session(), session()];
        assert_eq!(recommended(16384, 10000, 30, &entries), 5120);
        assert_eq!(recommended(16384, 5000, 30, &entries), 3072);
        assert_eq!(recommended(16384, 1200, 30, &entries), 0);
        entries[0]
            .sample
            .as_mut()
            .unwrap()
            .summary
            .as_mut()
            .unwrap()
            .mods
            .push("new@1".into());
        assert_eq!(recommended(16384, 10000, 30, &entries), 4096);
    }

    #[test]
    fn respects_java_and_existing_flags() {
        let mut args = vec!["-Xmx4096M".to_string(), "-Xms512M".to_string()];
        let tuned = tune_args(&balanced(), 21, &mut args, Some(6144));
        assert_eq!(tuned.heap, 6144);
        assert_eq!(args[0], "-Xmx6144M");
        assert!(args.iter().any(|a| a == "-XX:+UseG1GC"));
        assert_eq!(args.last().unwrap(), "-Dmoss.recordPerformance=true");
        let mut other = vec!["-Xmx2048M".into(), "-XX:+UseZGC".into()];
        tune_args(&balanced(), 21, &mut other, Some(512));
        assert!(!other.iter().any(|a| a == "-XX:+UseG1GC"));
        assert_eq!(other[0], "-Xmx2048M");
        assert_eq!(recommended(8192, 4096, 300, &[]), 2560);
        assert_eq!(recommended(32768, 24000, 180, &[]), 6144);
    }
}
