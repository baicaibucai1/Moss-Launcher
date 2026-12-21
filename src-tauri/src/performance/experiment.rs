//! A per-instance runtime cap, never a write to the game's graphics settings.
use super::*;

const PATH: &str = ".mossbridge/distance-trial.json";

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
struct Metrics {
    fps: f64,
    low: f64,
    p99: f64,
}
impl Metrics {
    fn mean(self, other: Self) -> Self {
        Self {
            fps: (self.fps + other.fps) / 2.,
            low: (self.low + other.low) / 2.,
            p99: (self.p99 + other.p99) / 2.,
        }
    }
    fn useful(self, base: Self) -> bool {
        self.low >= base.low * 1.05 && self.fps >= base.fps * 0.97 && self.p99 <= base.p99 * 1.03
    }
}
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Phase {
    Testing,
    Kept,
    Reverted,
}
#[derive(Serialize, Deserialize, Clone)]
pub(super) struct Trial {
    environment: String,
    scene: String,
    group: String,
    original: u32,
    base: Metrics,
    phase: Phase,
    attempts: u8,
    count: u8,
    result: Metrics,
    reason: String,
}

fn digest(bytes: impl AsRef<[u8]>) -> String {
    hex::encode(Sha256::digest(bytes))
}
fn environment(i: &ActiveInstance) -> Result<String> {
    Ok(digest(serde_json::to_vec(&(
        crate::diagnosis::key(i)?,
        read(&i.game_root, PROFILE, 16384)?,
        &i.java,
        i.memory_mb,
        &i.jvm_args,
        &i.game_args,
    ))?))
}
fn valid_scene(key: &str) -> bool {
    key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit())
}

fn measurement(session: &Session, env: &str, cap: u32) -> Option<(String, Metrics)> {
    let sample = session.sample.as_ref()?;
    let s = sample.summary.as_ref()?;
    let original = sample.configured_distance;
    if !session.clean
        || session.adaptive
        || session.environment != env
        || env.is_empty()
        || !valid_scene(&sample.scene)
        || sample.gpu.trim().is_empty()
        || sample.max_heap_mb == 0
        || !(8..=32).contains(&original)
        || sample.trial_distance != cap
        || (cap != 0 && cap != original - 2)
        || sample.distance != if cap == 0 { original } else { cap }
        || !s.valid()
        || s.windows < 3
        || s.fps <= 0.
        || s.low <= 0.
        || s.p99 <= 0.
        || s.pressure >= s.windows.div_ceil(3)
    {
        return None;
    }
    let group = digest(
        serde_json::to_vec(&(
            &sample.scene,
            original,
            &sample.gpu,
            sample.max_heap_mb,
            &s.mods,
        ))
        .ok()?,
    );
    Some((
        group,
        Metrics {
            fps: s.fps,
            low: s.low,
            p99: s.p99,
        },
    ))
}

fn proposal(history: &[Session], env: &str) -> Option<Trial> {
    let mut seen = std::collections::HashMap::new();
    for session in history {
        let Some((group, metrics)) = measurement(session, env, 0) else {
            continue;
        };
        let sample = session.sample.as_ref()?;
        let s = sample.summary.as_ref()?;
        // A normal recent result interrupts the low-frame streak in this scene.
        let slow = s.slow >= s.windows.div_ceil(3);
        if let Some(previous) = seen.insert(group.clone(), slow.then_some(metrics)) {
            if let (true, Some(base)) = (slow, previous) {
                return Some(Trial {
                    environment: env.to_owned(),
                    scene: sample.scene.clone(),
                    group,
                    original: sample.configured_distance,
                    base: base.mean(metrics),
                    phase: Phase::Testing,
                    attempts: 0,
                    count: 0,
                    result: Metrics::default(),
                    reason: String::new(),
                });
            }
            seen.insert(group, None);
        }
    }
    None
}

impl Trial {
    fn assess(&mut self, s: &Session) {
        if !s.clean {
            self.phase = Phase::Reverted;
            self.reason = "上次游戏异常退出，已撤销视距限制。".into();
            return;
        }
        if self.phase != Phase::Testing {
            return;
        }
        self.attempts += 1;
        if let Some((group, m)) = measurement(s, &self.environment, self.original - 2)
            && group == self.group
        {
            self.result = if self.count == 0 {
                m
            } else {
                self.result.mean(m)
            };
            self.count += 1;
        }
        if self.count == 2 {
            if self.result.useful(self.base) {
                self.phase = Phase::Kept;
                self.reason = "低帧改善达标，已保留该场景的视距限制。".into();
            } else {
                self.phase = Phase::Reverted;
                self.reason = "改善未达标，已恢复原视距。".into();
            }
        } else if self.attempts >= 4 {
            self.phase = Phase::Reverted;
            self.reason = "四次运行未取得两组可比结果，已停止试验。".into();
        }
    }
}

fn load(i: &ActiveInstance) -> Result<Option<Trial>> {
    let Some(bytes) = read(&i.state_root, PATH, 8192)? else {
        return Ok(None);
    };
    let trial: Option<Trial> = serde_json::from_slice(&bytes)?;
    if let Some(t) = &trial {
        ensure!(
            valid_scene(&t.scene)
                && (8..=32).contains(&t.original)
                && t.count <= 2
                && t.attempts <= 4
                && (t.phase != Phase::Testing || (t.count < 2 && t.attempts < 4)),
            "视距试验记录无效"
        );
    }
    Ok(trial)
}
fn save(i: &ActiveInstance, t: Option<&Trial>) -> Result<()> {
    let dir = safe_directory(&i.state_root, ".mossbridge")?;
    atomic_write_file(&dir.join("distance-trial.json"), &serde_json::to_vec(&t)?)
}
pub(super) fn stop(i: &ActiveInstance) -> Result<()> {
    if !matches!(load(i), Ok(None)) {
        save(i, None)?
    }
    Ok(())
}

pub(super) fn prepare(i: &ActiveInstance, tuning: &mut Tuning, args: &mut Vec<String>) {
    if tuning.adaptive || args.iter().any(|a| a.starts_with("-Dmoss.trial")) {
        return;
    }
    let Ok(env) = environment(i) else { return };
    tuning.environment = env;
    if let Ok(Some(t)) = load(i)
        && t.environment == tuning.environment
        && t.phase != Phase::Reverted
    {
        args.push(format!("-Dmoss.trialScene={}", t.scene));
        args.push(format!("-Dmoss.trialDistance={}", t.original - 2));
        tuning.trial = Some(t);
    }
}

pub(super) fn observe(i: &ActiveInstance, tuning: &Tuning, s: &Session) -> Result<()> {
    if let Some(mut t) = tuning.trial.clone() {
        t.assess(s);
        save(i, Some(&t))?;
    }
    Ok(())
}

fn inspect(
    i: &ActiveInstance,
    files: &Files,
    history: &[Session],
) -> Result<(Value, Option<Trial>)> {
    let plan = decode(files.saved.as_deref())?.map(|saved| saved.plan);
    if !plan.is_some_and(|p| p.record && !p.adaptive)
        || i.jvm_args.iter().any(|a| a.starts_with("-Dmoss.trial"))
    {
        return Ok((
            json!({"state":"off","reason":"开启保存游戏报告，关闭自适应视距，移除自定义试验参数后应用。"}),
            None,
        ));
    }
    let env = environment(i)?;
    if let Some(t) = load(i)? {
        if t.environment != env {
            return Ok((
                json!({"state":"stale","reason":"实例环境已变化，限制已暂停。请清除旧试验，重新采样。"}),
                None,
            ));
        }
        return Ok((
            json!({"state":t.phase,"original":t.original,"cap":t.original-2,"count":t.count,
            "base":t.base,"result":t.result,"reason":t.reason}),
            None,
        ));
    }
    if let Some(t) = proposal(history, &env) {
        return Ok((
            json!({"state":"ready","original":t.original,"cap":t.original-2,"base":t.base,
            "proposal":digest(serde_json::to_vec(&t)?),"reason":"同一场景两次出现低帧，可以试降两格视距。"}),
            Some(t),
        ));
    }
    Ok((
        json!({"state":"collecting","reason":"在同一区域和画质下各玩至少 30 秒并正常退出两次。持续低帧且无明显 GC 压力时提供建议。"}),
        None,
    ))
}

pub(super) fn status(i: &ActiveInstance, files: &Files, history: &[Session]) -> Value {
    inspect(i, files, history).map(|(v, _)| v).unwrap_or_else(
        |_| json!({"state":"stale","reason":"无法读取试验记录或实例信息，请检查文件后清除记录。"}),
    )
}

#[tauri::command]
pub async fn change_distance_trial(
    state: tauri::State<'_, AppState>,
    instance_id: String,
    token: String,
    proposal: Option<String>,
) -> Result<(), String> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || -> Result<()> {
        let _guard = BusyGuard::acquire(&state).context("请等待其他任务完成")?;
        ensure!(state.active_launch()?.is_none(), "请先正常退出游戏");
        let i = state.active_instance()?;
        ensure!(i.id == instance_id, "当前实例已切换");
        let files = Files::load(&i.game_root)?;
        ensure!(files.token() == token, "设置有变化，请重新读取");
        let Some(key) = proposal else { return stop(&i) };
        let mut sessions = history(&i.game_root);
        sessions.retain(|s| s.scope == scope(&i));
        let (view, t) = inspect(&i, &files, &sessions)?;
        ensure!(
            t.is_some() && view["proposal"].as_str() == Some(&key),
            "建议已变化，请重新读取"
        );
        save(&i, t.as_ref())
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| format!("{e:#}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(cap: u32, low: f64) -> Session {
        Session {
            clean: true,
            environment: "env".into(),
            sample: Some(GameSample {
                scene: "a".repeat(64),
                configured_distance: 12,
                trial_distance: cap,
                distance: if cap == 0 { 12 } else { cap },
                gpu: "gpu".into(),
                max_heap_mb: 4096,
                summary: Some(Summary {
                    windows: 3,
                    worst_at: 1,
                    active_ms: 30000,
                    fps: 45.,
                    low,
                    p99: 52.,
                    slow: 1,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }
    fn baseline() -> Trial {
        proposal(&[run(0, 19.), run(0, 21.)], "env").unwrap()
    }

    #[test]
    fn rejects_short_mixed_changed_and_gc_bound_runs() {
        for field in 0..8 {
            let mut b = run(0, 20.);
            let sample = b.sample.as_mut().unwrap();
            let summary = sample.summary.as_mut().unwrap();
            match field {
                0 => sample.scene.clear(),
                1 => sample.gpu = "other".into(),
                2 => summary.windows = 2,
                3 => summary.pressure = 1,
                4 => sample.max_heap_mb = 8192,
                5 => summary.mods.push("another@1".into()),
                6 => b.clean = false,
                _ => b.adaptive = true,
            }
            assert!(proposal(&[b, run(0, 20.)], "env").is_none());
        }
    }
    #[test]
    fn keeps_repeatable_gain_only_and_reverts_after_crash() {
        let mut t = baseline();
        t.assess(&run(10, 22.));
        assert!(t.phase == Phase::Testing);
        t.assess(&run(10, 21.));
        assert!(t.phase == Phase::Kept);
        t.assess(&Session::default());
        assert!(t.phase == Phase::Reverted);
        let mut t = baseline();
        t.assess(&run(10, 20.));
        t.assess(&run(10, 21.));
        assert!(t.phase == Phase::Reverted);
        let mut t = baseline();
        for _ in 0..4 {
            t.assess(&run(0, 30.));
        }
        assert!(t.phase == Phase::Reverted && t.count == 0);
        let mut t = baseline();
        let mut slow = run(10, 30.);
        slow.sample.as_mut().unwrap().summary.as_mut().unwrap().p99 = 65.;
        t.assess(&slow);
        t.assess(&slow);
        assert!(t.phase == Phase::Reverted);
    }

    #[test]
    fn cap_is_instance_scoped_and_reversible_without_editing_options() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut i = ActiveInstance {
            id: "demo".into(),
            name: "test".into(),
            game_root: dir.path().into(),
            state_root: dir.path().join("state"),
            runtime_root: dir.path().into(),
            minecraft_version: Some("1.21.1".into()),
            server: String::new(),
            auto_join: false,
            loader: None,
            account: None,
            java: Default::default(),
            memory_mb: 4096,
            jvm_args: vec![],
            game_args: vec![],
            isolation: Default::default(),
            managed_files_version: 0,
        };
        fs::create_dir(&i.state_root)?;
        fs::write(i.game_root.join(OPTIONS), "renderDistance:12")?;
        let mut t = baseline();
        t.environment = environment(&i)?;
        save(&i, Some(&t))?;
        let args = |i: &ActiveInstance| {
            let mut args = Vec::new();
            prepare(i, &mut Tuning::default(), &mut args);
            args
        };
        assert!(args(&i).contains(&"-Dmoss.trialDistance=10".to_string()));
        i.memory_mb = 8192;
        assert!(args(&i).is_empty());
        i.memory_mb = 4096;
        stop(&i)?;
        assert!(args(&i).is_empty());
        assert_eq!(
            fs::read_to_string(i.game_root.join(OPTIONS))?,
            "renderDistance:12"
        );
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn display_probe_handles_headless_and_multi_gpu() {
        let (_, names, cards, displays) = hardware();
        eprintln!("{} adapters, {} displays", cards.len(), displays.len());
        for c in cards {
            assert!(names.iter().any(|n| c["name"] == *n));
        }
        for d in displays {
            assert!(d["width"].is_u64() && d["height"].is_u64());
        }
    }
}
