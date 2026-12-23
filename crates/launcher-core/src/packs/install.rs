use super::*;
use crate::plan::{InstallStepKind, run_tracked};
use crate::task::TaskContext;
use InstallStepKind::{Commit, Compare, Detect, Download, Extract, Resolve, Verify};

pub(super) const STAGES: [(&str, InstallStepKind); 7] = [
    ("pack-inspect", Detect),
    ("pack-resolve", Resolve),
    ("pack-compare", Compare),
    ("pack-download", Download),
    ("pack-extract", Extract),
    ("pack-verify", Verify),
    ("pack-commit", Commit),
];

/// Keep the transaction alive from the first file write through the caller's
/// instance metadata hook. Dropping a failed plan restores the previous files.
pub fn install_pack_planned(
    pack_path: &Path,
    game_root: &Path,
    options: &PackInstallOptions,
    task: &TaskContext,
    before_commit: impl FnMut(&mut FileTransaction) -> Result<()> + Send + 'static,
    progress: impl FnMut(PackInstallProgress<'_>) + Send + 'static,
) -> Result<PackInstallReport> {
    run_pack_plan(
        pack_path,
        game_root,
        options,
        task,
        before_commit,
        progress,
        None,
    )
}

/// Update only after resolution and comparison have succeeded. A failed or
/// cancelled snapshot must never reach the first transaction write.
pub fn update_pack_planned(
    pack_path: &Path,
    game_root: &Path,
    options: &PackInstallOptions,
    task: &TaskContext,
    snapshot: impl FnOnce() -> Result<()> + Send + 'static,
) -> Result<PackInstallReport> {
    if options.update_owner.is_none() {
        bail!("缺少原整合包记录");
    }
    run_pack_plan(
        pack_path,
        game_root,
        options,
        task,
        |_| Ok(()),
        |_| {},
        Some(Box::new(snapshot)),
    )
}

type SnapshotHook = Box<dyn FnOnce() -> Result<()> + Send>;

fn run_pack_plan(
    pack_path: &Path,
    game_root: &Path,
    options: &PackInstallOptions,
    task: &TaskContext,
    before_commit: impl FnMut(&mut FileTransaction) -> Result<()> + Send + 'static,
    mut progress: impl FnMut(PackInstallProgress<'_>) + Send + 'static,
    snapshot: Option<SnapshotHook>,
) -> Result<PackInstallReport> {
    let meter = task.clone();
    let job = PackJob::new(
        pack_path,
        game_root,
        options,
        &task.cancel_token(),
        before_commit,
        move |event: PackInstallProgress<'_>| {
            meter.set_steps(event.current as u64, event.total as u64);
            progress(event);
        },
    );
    let mut stages = STAGES.to_vec();
    if snapshot.is_some() {
        stages.insert(3, ("pack-backup", InstallStepKind::Apply));
    }
    let mut result = run_tracked(
        "modpack",
        stages,
        task,
        (job, snapshot, false),
        |(job, snapshot, saved), kind, task| {
            if kind == InstallStepKind::Apply {
                task.set_phase("pack-backup");
                task.set_steps(0, 0);
                task.cancel_token().check()?;
                if job.prepared.as_ref().context("缺少更新计划")?.changes {
                    snapshot.take().context("缺少更新快照操作")?()
                        .context("更新前快照失败，已停止更新")?;
                    *saved = true;
                }
                return Ok(());
            }
            if let Some((phase, _)) = STAGES.iter().find(|(_, k)| *k == kind) {
                task.set_phase(*phase);
            }
            if !matches!(kind, Download | Extract) {
                task.set_steps(0, 0);
            }
            let step = job.execute(kind);
            if *saved {
                step.context(
                    "整合包更新未完成。已保留更新前快照，可在「快照与回退」检查差异并恢复",
                )?;
            } else {
                step?;
            }
            if kind == Compare {
                task.record_cache_hits(job.report.cached_files);
            }
            Ok(())
        },
    )?;
    result.0.report.snapshot_ready = result.2;
    Ok(result.0.report)
}

// Source-only changes also need a rollback point. A no-op must not create a
// new ledger revision or advance the rotation of automatic snapshots.
fn changes_instance(plan: &UpdatePlan) -> bool {
    plan.entries.iter().any(|entry| match entry.change {
        UpdateChange::Added | UpdateChange::Changed | UpdateChange::Deleted => true,
        UpdateChange::Unchanged => match (&entry.existing, &entry.desired) {
            (Some(old), Some(new)) => {
                old.source != new.source
                    || old.owner != new.owner
                    || old.relative_path != new.relative_path
                    || old.protection != new.protection
                    || new.sha256.as_deref() != Some(&old.expected_sha256)
                    || old.expected_sha256 != old.applied_sha256
            }
            (None, _) => false,
            _ => true,
        },
        _ => false,
    })
}

struct Inspected {
    descriptor: PackDescriptor,
    game_root: PathBuf,
    managed_store: ManagedFileStore,
    pack_owner: String,
    pack_source: String,
    update_options: UpdateOptions,
}

struct Contents {
    files: Vec<InstallFile>,
    overrides: Vec<InstallableOverride>,
    curseforge_api_key: Option<String>,
    fresh: bool,
}

struct Prepared {
    changes: bool,
    cache: crate::integrity::IntegrityCache,
    plan: UpdatePlan,
    archive: Option<ZipArchive<extract::Reader>>,
}

pub(super) struct PackJob<C, F> {
    path: PathBuf,
    root: PathBuf,
    options: PackInstallOptions,
    cancel: CancelToken,
    before_commit: C,
    progress: F,
    inspected: Option<Inspected>,
    contents: Option<Contents>,
    prepared: Option<Prepared>,
    transaction: Option<FileTransaction>,
    stage: Option<PathBuf>,
    pub(super) report: PackInstallReport,
}

impl<C, F> PackJob<C, F>
where
    C: FnMut(&mut FileTransaction) -> Result<()>,
    F: FnMut(PackInstallProgress<'_>),
{
    pub(super) fn new(
        path: &Path,
        root: &Path,
        options: &PackInstallOptions,
        cancel: &CancelToken,
        before_commit: C,
        progress: F,
    ) -> Self {
        Self {
            path: path.into(),
            root: root.into(),
            options: options.clone(),
            cancel: cancel.clone(),
            before_commit,
            progress,
            inspected: None,
            contents: None,
            prepared: None,
            transaction: None,
            stage: None,
            report: PackInstallReport::default(),
        }
    }
    pub(super) fn execute(&mut self, kind: InstallStepKind) -> Result<()> {
        self.cancel.check()?;
        match kind {
            Detect => self.inspect(),
            Resolve => self.resolve(),
            Compare => self.compare(),
            Download => self.download(),
            Extract => self.extract(),
            Verify => self.verify(),
            Commit => {
                let mut tx = self.transaction.take().context("整合包事务未就绪")?;
                (self.before_commit)(&mut tx)?;
                self.cancel.check()?;
                tx.commit()?;
                if let Some(prepared) = self.prepared.as_mut()
                    && let Err(e) = prepared.cache.save()
                {
                    eprintln!("无法保存整合包校验缓存，下次将重新校验：{e}");
                }
                Ok(())
            }
            _ => unreachable!(),
        }
    }

    fn inspect(&mut self) -> Result<()> {
        let pack_path = self.path.as_path();
        let game_root = self.root.as_path();
        let options = &self.options;
        let descriptor = inspect_pack(pack_path)?;
        if descriptor.game_version.is_none() {
            bail!("整合包未声明 Minecraft 版本，无法安全安装");
        }
        match descriptor.format {
            PackFormat::CompleteZip | PackFormat::MultiMc => {
                if descriptor
                    .missing
                    .iter()
                    .any(|v| matches!(v.as_str(), "gameDirectory" | "unsupportedComponent"))
                {
                    bail!("MultiMC 缺少明确游戏目录或包含不支持的必要组件");
                }
                let contains_mods = descriptor
                    .content
                    .iter()
                    .any(|content| content.path.eq_ignore_ascii_case("mods"));
                if descriptor.loader.is_none() && contains_mods {
                    bail!("完整实例 ZIP 包含 mods，但无法确定加载器版本，已阻止安装");
                }
            }
            PackFormat::Modrinth | PackFormat::CurseForge => {}
        }
        crate::paths::safe_absolute_directory(game_root)
            .with_context(|| format!("创建游戏目录 {} 失败", game_root.display()))?;
        let game_root = dunce::canonicalize(game_root)
            .with_context(|| format!("解析游戏目录 {} 失败", game_root.display()))?;
        let recovered =
            FileTransaction::recover(&game_root).context("恢复上次中断的整合包安装失败")?;
        if recovered > 0 {
            eprintln!("已恢复 {recovered} 个中断的整合包安装事务");
        }
        let managed_load =
            ManagedFileStore::load_or_recover(&game_root).context("读取受管理文件记录失败")?;
        if let Some(warning) = managed_load.warning.as_deref() {
            eprintln!("{warning}");
        }
        let managed_store = managed_load.store;
        let pack_owner = if let Some(existing) = &options.update_owner {
            let mut records = managed_store
                .files
                .iter()
                .filter(|r| r.owner.starts_with("pack:"))
                .peekable();
            let prefix = format!("{} ", descriptor.format.label());
            if options.owner_id.is_some()
                || records.peek().is_none()
                || records.any(|r| r.owner != *existing || !r.source.starts_with(&prefix))
            {
                bail!("整合包来源或格式与原实例不一致，无法增量更新");
            }
            let fallback = existing.starts_with("pack:zip:")
                || existing.starts_with("pack:source:")
                || existing
                    .strip_prefix("pack:curseforge:")
                    .is_some_and(|id| id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()));
            if !fallback
                && pack_owner_with_cancel(&descriptor, pack_path, None, &self.cancel)? != *existing
            {
                bail!("整合包项目 ID 不一致，已阻止更新");
            }
            existing.clone()
        } else {
            pack_owner_with_cancel(
                &descriptor,
                pack_path,
                options.owner_id.as_deref(),
                &self.cancel,
            )?
        };
        let pack_source = format!(
            "{} {}",
            descriptor.format.label(),
            descriptor.version.trim()
        );
        let update_options = UpdateOptions {
            protect_user_data: options.protect_user_data,
            protected_prefixes: options.protected_prefixes.clone(),
            allow_unowned_overwrite: false,
        };

        self.inspected = Some(Inspected {
            descriptor,
            game_root,
            managed_store,
            pack_owner,
            pack_source,
            update_options,
        });
        Ok(())
    }
    fn resolve(&mut self) -> Result<()> {
        let Inspected {
            descriptor,
            game_root,
            managed_store,
            ..
        } = self.inspected.as_ref().context("整合包未识别")?;
        let pack_path = self.path.as_path();
        let options = &self.options;
        let cancel = &self.cancel;
        let files;
        let mut overrides;
        let curseforge_api_key: Option<String>;
        match descriptor.format {
            PackFormat::Modrinth => {
                curseforge_api_key = None;
                overrides = scan_modrinth_overrides(pack_path)?;
                files = descriptor
                    .files
                    .iter()
                    .filter(|file| matches!(file.side, FileSide::Client | FileSide::Both))
                    .map(|file| {
                        Ok(InstallFile {
                            relative_path: file.path.clone(),
                            size: file.size,
                            sha256: file.sha256.clone(),
                            sha1: file.sha1.clone(),
                            sha512: file.sha512.clone(),
                            download_urls: file.downloads.clone(),
                            local_path: None,
                            curseforge_protected: false,
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;
            }
            PackFormat::CurseForge => {
                curseforge_api_key = match options.curseforge_api_key.as_deref() {
                    _ if !descriptor.packages.iter().any(|p| p.required) => None,
                    Some(value) if !value.trim().is_empty() => Some(value.to_string()),
                    _ => crate::configured_curseforge_api_key()
                        .context("读取 CurseForge API key 失败")?,
                };
                let resolved = curseforge::plan_install(
                    &descriptor.packages,
                    curseforge_api_key.as_deref(),
                    options.wait_for_downloads.as_ref(),
                    pack_path,
                    cancel,
                )?;
                files = resolved
                    .into_iter()
                    .map(|file| InstallFile {
                        relative_path: file.relative_path,
                        size: file.size,
                        sha256: None,
                        sha1: Some(file.sha1),
                        sha512: None,
                        local_path: file.local_path,
                        download_urls: file.download_url.into_iter().collect(),
                        curseforge_protected: file.requires_api_key,
                    })
                    .collect::<Vec<_>>();
                overrides = scan_curseforge_overrides(pack_path)?;
            }
            PackFormat::CompleteZip | PackFormat::MultiMc => {
                curseforge_api_key = None;
                files = Vec::new();
                overrides = scan_complete_zip_install_entries(pack_path)?;
                if overrides.is_empty() {
                    bail!("实例 ZIP 中没有可导入的客户端文件");
                }
            }
        }

        // Empty pre-created roots can also use directory publication. Seeding
        // bundled worlds/options still requires an explicitly new instance.
        let fresh = options.update_owner.is_none() && managed_store.files.is_empty();
        let seed = options.seed_bundled_worlds
            && fresh
            && !game_root.join("saves").try_exists()?
            && !game_root.join("options.txt").try_exists()?;
        let worlds: HashSet<String> = overrides
            .iter()
            .filter_map(|entry| {
                entry
                    .relative_path
                    .strip_prefix("saves/")?
                    .strip_suffix("/level.dat")
                    .map(str::to_owned)
            })
            .collect();
        overrides.retain(|entry| {
            let path = entry.relative_path.as_str();
            !paths::is_reserved_instance_path(path)
                || (seed
                    && (path == "options.txt"
                        || path
                            .strip_prefix("saves/")
                            .and_then(|p| p.split_once('/'))
                            .is_some_and(|(name, _)| worlds.contains(name))))
        });
        validate_install_paths(&files, &overrides)?;

        self.contents = Some(Contents {
            files,
            overrides,
            curseforge_api_key,
            fresh,
        });
        Ok(())
    }
    fn compare(&mut self) -> Result<()> {
        let Inspected {
            game_root,
            managed_store,
            pack_owner,
            pack_source,
            update_options,
            ..
        } = self.inspected.as_ref().context("整合包未识别")?;
        let Contents {
            files, overrides, ..
        } = self.contents.as_ref().context("未解析安装内容")?;
        let options = &self.options;
        let cancel = &self.cancel;
        let pack_path = self.path.as_path();
        let upgrading = options.update_owner.is_some() && !managed_store.files.is_empty();
        let mut desired = Vec::with_capacity(files.len() + overrides.len());
        for file in files {
            let mut hash = file.sha256.clone();
            if upgrading && hash.is_none() {
                let path = paths::safe_destination_for_inspection(game_root, &file.relative_path)?;
                if path.try_exists()? {
                    // Convert a matching SHA-1/SHA-512 to the ledger's SHA-256 without downloading.
                    hash = download::verify_existing(
                        &path,
                        &pack_download_item(game_root, file),
                        cancel,
                    )?;
                }
            }
            desired.push(DesiredManagedFile::new(
                &file.relative_path,
                pack_source,
                pack_owner,
                hash,
            ));
        }
        let mut archive = if !overrides.is_empty() {
            Some(ZipArchive::new(extract::Reader::open(pack_path)?)?)
        } else {
            None
        };
        if let Some(archive) = &mut archive {
            let hashes = if upgrading {
                crate::integrity::ordered_file_checks(
                    overrides,
                    || (archive.clone(), vec![0; 64 * 1024]),
                    |(reader, buffer), entry| {
                        cancel.check()?;
                        if is_pack_seed(&entry.relative_path) {
                            return Ok(None);
                        }
                        let mut input = reader.by_name(&entry.archive_name)?.take(entry.size + 1);
                        let mut digest = Sha256::new();
                        loop {
                            cancel.check()?;
                            let n = input.read(buffer)?;
                            if n == 0 {
                                break;
                            }
                            digest.update(&buffer[..n]);
                        }
                        if input.limit() != 1 {
                            bail!("覆盖文件大小不符：{}", entry.relative_path);
                        }
                        Ok(Some(hex::encode(digest.finalize())))
                    },
                )?
            } else {
                vec![None; overrides.len()]
            };
            for (entry, hash) in overrides.iter().zip(hashes) {
                if !is_pack_seed(&entry.relative_path) {
                    desired.push(DesiredManagedFile::new(
                        &entry.relative_path,
                        pack_source,
                        pack_owner,
                        hash,
                    ));
                }
            }
        }
        let cache = crate::integrity::IntegrityCache::pack(game_root);
        let plan = build_update_plan_cached(
            game_root,
            managed_store,
            &desired,
            update_options,
            pack_owner,
            cancel,
            Some((&cache, &mut self.report.cached_files)),
        )?;

        self.prepared = Some(Prepared {
            changes: !upgrading || changes_instance(&plan),
            plan,
            archive,
            cache,
        });
        Ok(())
    }
    fn download(&mut self) -> Result<()> {
        let game_root = &self.inspected.as_ref().context("整合包未识别")?.game_root;
        let Contents {
            files,
            overrides,
            curseforge_api_key,
            fresh,
        } = self.contents.as_ref().context("未解析安装内容")?;
        let plan = &self.prepared.as_ref().context("缺少更新计划")?.plan;
        let client = http::client_with_timeout(Duration::from_secs(30 * 60))?;
        let cancel = &self.cancel;
        let progress = &mut self.progress;
        let report = &mut self.report;
        let mut transaction = FileTransaction::new(game_root, "pack-install")?;
        let stage = if *fresh
            && fs::read_dir(game_root)?.all(|entry| {
                entry.is_ok_and(|item| {
                    item.file_name() == ".mossbridge-tx" || item.file_name() == ".mossbridge"
                })
            }) {
            Some(transaction.staging_directory()?)
        } else {
            None
        };

        let target = stage.as_deref().unwrap_or(game_root);
        let total = files.len() + overrides.len();
        for (index, file) in files.iter().enumerate() {
            cancel.check()?;
            let current = index + 1;
            progress(PackInstallProgress {
                current,
                total,
                path: &file.relative_path,
            });
            if !plan.should_write(&file.relative_path) {
                report.skipped_files += 1;
                record_plan_skip(report, plan.entries_for(&file.relative_path));
                continue;
            }
            plan.validate_write(&file.relative_path, game_root, cancel)?;
            let destination = safe_destination(target, &file.relative_path)?;
            if stage.is_none() {
                transaction.prepare_path(&destination)?;
            }
            cancel.check()?;
            if let Some(source) = &file.local_path {
                let metadata = source.symlink_metadata()?;
                if !metadata.is_file() || paths::is_link_or_reparse(&metadata) {
                    bail!("本地文件已变更：{}", file.relative_path);
                }
                write_override_atomic(File::open(source)?, &destination, file.size)?;
                let digest = http::sha1_file_with_cancel(&destination, cancel)?;
                if file.sha1.as_deref() != Some(digest.as_str()) {
                    bail!("本地文件校验失败：{}", file.relative_path);
                }
                report.installed_files += 1;
                continue;
            }
            let download_report =
                download_pack_file(&client, target, file, curseforge_api_key.as_deref(), cancel)?;
            if download_report.status == DownloadStatus::Downloaded {
                report.installed_files += 1;
                report.downloaded_bytes = report
                    .downloaded_bytes
                    .checked_add(download_report.bytes)
                    .context("整合包下载大小溢出")?;
            } else {
                report.skipped_files += 1;
            }
        }

        self.transaction = Some(transaction);
        self.stage = stage;
        Ok(())
    }
    fn extract(&mut self) -> Result<()> {
        let game_root = &self.inspected.as_ref().context("整合包未识别")?.game_root;
        let Contents {
            files, overrides, ..
        } = self.contents.as_ref().context("未解析安装内容")?;
        let Prepared { plan, archive, .. } = self.prepared.as_mut().context("缺少更新计划")?;
        let transaction = self.transaction.as_mut().context("整合包事务未就绪")?;
        let Some(archive) = archive.take() else {
            return Ok(());
        };
        // On a fresh install the entire directory is published in verify().
        // Updates instead move each completed file through the existing journal.
        let stage = transaction.staging_directory()?;
        let fresh = self.stage.is_some();
        let total = files.len() + overrides.len();
        let mut current = files.len();
        let cancel = &self.cancel;
        let progress = &mut self.progress;
        let report = &mut self.report;
        let batch = extract::Batch {
            entries: overrides,
            stage: &stage,
            plan,
            cancel,
        };
        batch.run(archive, |item, source| {
            cancel.check()?;
            current += 1;
            let relative = &item.relative_path;
            progress(PackInstallProgress {
                current,
                total,
                path: relative,
            });
            cancel.check()?;
            let Some(source) = source else {
                report.skipped_files += 1;
                record_plan_skip(report, plan.entries_for(relative));
                return Ok(());
            };
            if !is_pack_seed(relative) {
                plan.validate_write(relative, game_root, cancel)?;
            }
            if !fresh {
                use crate::transaction::ExpectedPath;
                let destination = safe_destination(game_root, relative)?;
                let expected = match plan.entries_for(relative) {
                    Some(entry) if entry.change == UpdateChange::Changed => {
                        let record = entry.existing.as_ref().context("缺少整合包文件归属")?;
                        ExpectedPath::FileSha256(record.applied_sha256.clone())
                    }
                    _ => ExpectedPath::Absent,
                };
                transaction.prepare_path_verified(&destination, expected)?;
                cancel.check()?;
                fs::rename(&source, &destination)
                    .with_context(|| format!("写入整合包文件 {relative} 失败"))?;
            }
            report.override_files += 1;
            Ok(())
        })
    }
    fn verify(&mut self) -> Result<()> {
        let Inspected {
            game_root,
            managed_store,
            pack_owner,
            ..
        } = self.inspected.as_ref().context("整合包未识别")?;
        let Prepared {
            plan,
            cache,
            changes,
            ..
        } = self.prepared.as_mut().context("缺少更新计划")?;
        let transaction = self.transaction.as_mut().context("整合包事务未就绪")?;
        let cancel = &self.cancel;
        let report = &mut self.report;
        let stage = self.stage.take();
        cancel.check()?;
        if let Some(stage) = stage {
            transaction.publish_staged(&stage)?;
        }
        report.deleted_files = remove_deleted_files(game_root, plan, transaction, cancel)?;
        cancel.check()?;
        let mut next_store =
            plan.finalize_with_cache(game_root, managed_store, pack_owner, cancel, Some(cache))?;
        if *changes {
            next_store.persist_in_transaction(game_root, transaction)?;
        }

        Ok(())
    }
}
