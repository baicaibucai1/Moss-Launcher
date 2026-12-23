//! Shared desktop and CLI runtime preparation. Each stage depends on the previous
//! one because all stages publish into the same runtime and file-progress meter.
use crate::loader::{self, LoaderInstallProgress, LoaderInstallResult};
use crate::plan::InstallStepKind;
use crate::task::TaskContext;
use crate::transaction::FileTransaction;
use crate::version;
use crate::version_catalog::validate_version_id;
use crate::{GamePaths, LoaderRef};
#[cfg(test)]
use crate::{download::classify_task_error, plan::StepStatus};
use anyhow::{Context, Result};
use reqwest::blocking::Client;
use serde_json::Value;
use std::path::PathBuf;

pub enum RuntimeTarget {
    Official {
        game: String,
        loader: Option<LoaderRef>,
        java: Option<PathBuf>,
    },
    /// Resolve inheritance from disk without fetching a remote version catalog.
    Local(String),
}

impl RuntimeTarget {
    pub fn vanilla(game: impl Into<String>) -> Self {
        Self::Official {
            game: game.into(),
            loader: None,
            java: None,
        }
    }

    fn id(&self) -> &str {
        match self {
            Self::Official { game, .. } | Self::Local(game) => game,
        }
    }
}

#[derive(Default)]
struct State {
    metadata: Option<(Value, String)>,
    installed: Option<LoaderInstallResult>,
}

type MetadataSource = fn(&Client, &GamePaths, &str, &crate::CancelToken) -> Result<Value>;

struct Inputs<F> {
    client: Client,
    paths: GamePaths,
    target: RuntimeTarget,
    progress: F,
    official: MetadataSource,
}

impl State {
    fn execute(
        &mut self,
        kind: InstallStepKind,
        task: &TaskContext,
        inputs: &Inputs<impl Fn(LoaderInstallProgress)>,
    ) -> Result<()> {
        use InstallStepKind::{Detect, Download, EnsureBase, EnsureLoader};
        let Inputs {
            client,
            paths,
            target,
            progress,
            official,
        } = inputs;
        let cancel = task.cancel_token();
        let game = target.id();
        let report = |event: LoaderInstallProgress| {
            task.set_phase(event.stage);
            progress(event);
        };
        task.check_cancelled()?;
        match kind {
            Detect => {
                report(LoaderInstallProgress {
                    stage: "checking",
                    message: format!("正在检查 Minecraft {game} 安装环境"),
                });
                validate_version_id(game)?;
                if let RuntimeTarget::Official {
                    loader: Some(loader),
                    java,
                    ..
                } = target
                {
                    loader::validate_loader(game, loader, java.as_deref())?;
                }
                FileTransaction::recover(&paths.runtime_root).context("恢复运行时中断事务失败")?;
                paths.ensure()?;
            }
            Download => {
                report(LoaderInstallProgress {
                    stage: "downloading",
                    message: format!("正在读取 Minecraft {game} 版本信息"),
                });
                self.metadata = Some(match target {
                    RuntimeTarget::Local(_) => version::load_merged_version(paths, game)?,
                    RuntimeTarget::Official { .. } => {
                        (official(client, paths, game, &cancel)?, game.into())
                    }
                });
            }
            EnsureBase => {
                let (json, parent) = self.metadata.take().context("缺少版本信息")?;
                report(LoaderInstallProgress {
                    stage: "downloading",
                    message: format!("正在校验 Minecraft {game} 客户端、资源与运行库"),
                });
                let version = version::prepare_version_json(
                    client, paths, game, &parent, json, &cancel, None,
                )?;
                self.installed = Some(LoaderInstallResult {
                    version,
                    loader_id: game.into(),
                    reused: false,
                    installer_sha256: None,
                });
            }
            EnsureLoader => {
                let RuntimeTarget::Official {
                    loader: Some(loader),
                    java,
                    ..
                } = target
                else {
                    anyhow::bail!("缺少加载器配置")
                };
                let base = self.installed.take().context("缺少已校验的原版文件")?;
                self.installed = Some(loader::install_on_base(
                    client,
                    paths,
                    &base.version,
                    loader,
                    java.as_deref(),
                    report,
                    &cancel,
                )?);
            }
            _ => unreachable!(),
        }
        Ok(())
    }
}

pub fn install_runtime(
    client: &Client,
    paths: &GamePaths,
    target: RuntimeTarget,
    task: &TaskContext,
    progress: impl Fn(LoaderInstallProgress) + Send + Sync + 'static,
) -> Result<LoaderInstallResult> {
    run(
        client,
        paths,
        target,
        task,
        progress,
        version::official_metadata,
    )
}

fn run(
    client: &Client,
    paths: &GamePaths,
    target: RuntimeTarget,
    task: &TaskContext,
    progress: impl Fn(LoaderInstallProgress) + Send + Sync + 'static,
    official: MetadataSource,
) -> Result<LoaderInstallResult> {
    use InstallStepKind::{Detect, Download, EnsureBase, EnsureLoader};
    let mut stages = vec![
        ("detect", Detect),
        ("metadata", Download),
        ("base", EnsureBase),
    ];
    if matches!(
        target,
        RuntimeTarget::Official {
            loader: Some(_),
            ..
        }
    ) {
        stages.push(("loader", EnsureLoader));
    }
    let inputs = Inputs {
        client: client.clone(),
        paths: paths.clone(),
        target,
        progress,
        official,
    };
    let mut state = crate::plan::run_tracked(
        "minecraft-runtime",
        stages,
        task,
        State::default(),
        move |state, kind, task| state.execute(kind, task, &inputs),
    )?;
    state.installed.take().context("安装计划未生成可用版本")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LoaderKind, TaskErrorCode, TaskRegistry, http};
    use serde_json::json;
    use std::fs;

    fn fixture(paths: &GamePaths) -> Value {
        paths.ensure().unwrap();
        let dir = paths.version_dir("1.20.1");
        fs::create_dir_all(&dir).unwrap();
        let client = dir.join("1.20.1.jar");
        fs::write(&client, b"synthetic-client").unwrap();
        let index = paths.assets_dir().join("indexes/test.json");
        fs::create_dir_all(index.parent().unwrap()).unwrap();
        fs::write(&index, br#"{"objects":{}}"#).unwrap();
        let doc = json!({
          "id":"1.20.1",
          "downloads":{"client":{"url":"https://example.invalid/client","sha1":http::sha1_file(&client).unwrap()}},
          "assetIndex":{"id":"test","sha1":http::sha1_file(&index).unwrap(),"url":"https://example.invalid/index"},
          "libraries":[]
        });
        fs::write(paths.version_json("1.20.1"), doc.to_string()).unwrap();
        doc
    }

    fn fabric() -> RuntimeTarget {
        RuntimeTarget::Official {
            game: "1.20.1".into(),
            loader: Some(LoaderRef {
                kind: LoaderKind::Fabric,
                version: "0.16.0".into(),
            }),
            java: None,
        }
    }

    #[test]
    fn local_uses_only_cached_metadata_and_verifies_again() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = GamePaths::new(tmp.path());
        fixture(&paths);
        let job = TaskRegistry::new(2).start("version-install");
        let local = || {
            install_runtime(
                &Client::new(),
                &paths,
                RuntimeTarget::Local("1.20.1".into()),
                &job.context(),
                |_| {},
            )
        };
        let result = local().unwrap();
        assert_eq!(result.version.id, "1.20.1");
        let steps = job.task().snapshot().runtime_steps;
        assert_eq!(steps.len(), 3);
        assert!(steps.iter().all(|s| s.status == StepStatus::Completed));
        fs::write(paths.version_json("1.20.1"), "{}").unwrap();
        assert!(local().is_err());
        let steps = job.task().snapshot().runtime_steps;
        assert_eq!(steps[2].status, StepStatus::Failed);
        assert_eq!(steps[2].id, "base");
    }

    #[test]
    fn fabric_uses_one_base_and_revalidates_index_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = GamePaths::new(tmp.path());
        let meta = fixture(&paths);
        let id = "fabric-loader-0.16.0-1.20.1";
        fs::create_dir_all(paths.version_dir(id)).unwrap();
        fs::write(
            paths.version_json(id),
            json!({
                "id":id,"inheritsFrom":"1.20.1","mainClass":"test",
                "libraries":[{"name":"test:ignored:1","rules":[{"action":"disallow"}]}]
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            paths.version_dir(id).join(".mossbridge-complete"),
            "Fabric\n0.16.0\n",
        )
        .unwrap();
        let job = TaskRegistry::new(2).start("loader-install");
        let result = run(
            &Client::new(),
            &paths,
            fabric(),
            &job.context(),
            |_| {},
            |_, p, game, _| Ok(version::load_merged_version(p, game)?.0),
        )
        .unwrap();
        assert!(result.reused);
        assert_eq!(result.version.id, id);
        let steps = job.task().snapshot().runtime_steps;
        assert_eq!(
            steps.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            ["detect", "metadata", "base", "loader"]
        );
        let base = version::prepare_local_version(&Client::new(), &paths, "1.20.1").unwrap();
        let matches = |game, id, index: &Value| version::same_asset_index(&base, game, id, index);
        assert!(matches("1.20.1", "test", &meta["assetIndex"]));
        assert!(!matches("1.20.2", "test", &meta["assetIndex"]));
        assert!(!matches("1.20.1", "changed", &meta["assetIndex"]));
        assert!(!matches("1.20.1", "test", &json!({})));
        assert!(!matches("1.20.1", "test", &json!({"sha1":"a".repeat(40)})));
    }

    #[test]
    fn failure_preserves_typed_cause_and_skips_dependants() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = GamePaths::new(tmp.path());
        let job = TaskRegistry::new(2).start("game-install");
        let error = run(
            &Client::new(),
            &paths,
            fabric(),
            &job.context(),
            |_| {},
            |_, _, _, _| {
                Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "fixture").into())
            },
        )
        .unwrap_err();
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        let steps = job.task().snapshot().runtime_steps;
        assert_eq!(steps[1].status, StepStatus::Failed);
        assert!(steps[2..].iter().all(|s| s.status == StepStatus::Skipped));
    }

    #[test]
    fn cancel_between_stages_prevents_base_and_loader_and_keeps_file_counts() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = GamePaths::new(tmp.path());
        let job = TaskRegistry::new(2).start("game-install");
        let result = run(
            &Client::new(),
            &paths,
            fabric(),
            &job.context(),
            |_| {},
            |_, _, _, token| {
                token.begin_stage("assets", 17);
                token.finish_file();
                token.cancel();
                token.check()?;
                unreachable!()
            },
        );
        assert!(crate::task::is_cancelled_error(&result.unwrap_err()));
        let snap = job.task().snapshot();
        assert_eq!((snap.completed_steps, snap.total_steps), (1, 17));
        assert_eq!(snap.runtime_steps[0].status, StepStatus::Completed);
        assert_eq!(snap.runtime_steps[1].status, StepStatus::Cancelled);
        assert!(
            snap.runtime_steps[2..]
                .iter()
                .all(|s| matches!(s.status, StepStatus::Cancelled | StepStatus::Skipped))
        );
    }

    #[test]
    fn cancel_and_invalid_java_cannot_write_or_fetch() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = GamePaths::new(tmp.path().join("absent"));
        for cancelled in [false, true] {
            let job = TaskRegistry::new(2).start("game-install");
            if cancelled {
                job.task().cancel();
            }
            let target = RuntimeTarget::Official {
                game: "1.20.1".into(),
                loader: Some(LoaderRef {
                    kind: LoaderKind::Forge,
                    version: "47.4.22".into(),
                }),
                java: None,
            };
            let error = install_runtime(&Client::new(), &paths, target, &job.context(), |_| {})
                .unwrap_err();
            if cancelled {
                assert_eq!(classify_task_error(&error), TaskErrorCode::Cancelled);
            } else {
                assert!(error.to_string().contains("Java"));
            }
            assert!(!paths.root.exists());
        }
    }
}
