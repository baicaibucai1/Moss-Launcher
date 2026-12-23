use super::*;
use launcher_core::{PackInstallOptions, TaskRegistry, packs::install_pack_planned};
use std::time::Instant;
use zip::{ZipWriter, write::SimpleFileOptions};

const FILES: usize = 1200;
const CHANGES: usize = 12;
fn payload(n: usize, round: usize) -> String {
    let revision = (n / CHANGES + 1).min(round);
    let version = if n < round * CHANGES { revision } else { 0 };
    format!("{n:06}-{version}-{}", "abcdef01".repeat(256))
}
fn make_pack(path: &Path, round: usize) -> Result<()> {
    let mut zip = ZipWriter::new(fs::File::create(path)?);
    let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    zip.start_file("modrinth.index.json", opts)?;
    serde_json::to_writer(
        &mut zip,
        &serde_json::json!({"formatVersion":1,"game":"minecraft","name":"Bench","versionId":format!("1.{round}"),"files":[],"dependencies":{"minecraft":"1.21.1"}}),
    )?;
    for n in 0..FILES {
        zip.start_file(format!("overrides/kubejs/data/{n}.json"), opts)?;
        zip.write_all(payload(n, round).as_bytes())?;
    }
    zip.start_file("overrides/config/user.txt", opts)?;
    zip.write_all(b"default")?;
    zip.finish()?;
    Ok(())
}

#[test]
#[ignore = "offline synthetic incremental pack benchmark"]
fn bench_incremental() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let i = fixture(temp.path(), "bench");
    let dir = storage(&i.game_root, &i)?;
    let path = temp.path().join("bench.mrpack");
    let registry = TaskRegistry::new(8);
    let cancel = CancelToken::new();
    let config = i.game_root.join("config/user.txt");
    let extra = i.game_root.join("config/extra.txt");
    let unchanged = i.game_root.join("kubejs/data/1199.json");
    let mut stamp = None;
    for round in 0..=3 {
        make_pack(&path, round)?;
        let mut options = PackInstallOptions::default();
        if round > 0 {
            options.update_owner = Some(installed_pack(&i)?.unwrap().0);
        }
        let job = registry.start("instance-files");
        let start = Instant::now();
        let report = if round > 0 {
            let dir = dir.clone();
            let instance = i.clone();
            let token = cancel.clone();
            launcher_core::packs::update_pack_planned(
                &path,
                &i.game_root,
                &options,
                &job.context(),
                move || capture(&dir, &instance, Kind::Snapshot, None, "update", &token),
            )?
        } else {
            install_pack_planned(
                &path,
                &i.game_root,
                &options,
                &job.context(),
                |_| Ok(()),
                |_| {},
            )?
        };
        let elapsed = start.elapsed();
        let backup = job
            .task()
            .snapshot()
            .runtime_steps
            .iter()
            .find(|s| s.id == "pack-backup")
            .map_or(0, |s| s.elapsed_ms);
        assert_eq!(report.snapshot_ready, round > 0);
        eprintln!(
            "round={round} backup={}ms total={}ms written={} steps={:?}",
            backup,
            elapsed.as_millis(),
            report.override_files,
            job.task()
                .snapshot()
                .runtime_steps
                .iter()
                .map(|s| (&s.id, s.elapsed_ms))
                .collect::<Vec<_>>()
        );
        if round == 0 {
            fs::write(&config, b"edited")?;
            fs::write(&extra, b"mine")?;
            stamp = Some(fs::metadata(&unchanged)?.modified()?);
            continue;
        }
        assert_eq!(report.override_files, CHANGES);
        assert_eq!(fs::metadata(&unchanged)?.modified()?, stamp.unwrap());
        assert_eq!(fs::read(&config)?, b"edited");
        assert_eq!(fs::read(&extra)?, b"mine");
        for n in 0..FILES {
            assert_eq!(
                fs::read_to_string(i.game_root.join(format!("kubejs/data/{n}.json")))?,
                payload(n, round)
            );
        }
    }
    let start = Instant::now();
    capture(&dir, &i, Kind::Snapshot, None, "update", &cancel)?;
    let first = start.elapsed();
    capture(&dir, &i, Kind::Snapshot, None, "update", &cancel)?;
    eprintln!(
        "snapshot={}ms repeat={}ms",
        first.as_millis(),
        (start.elapsed() - first).as_millis()
    );
    let items = list(&dir, &i)?.0;
    assert_eq!(items.len(), 4);
    for b in items {
        incremental::verified(&dir, &b, &cancel)?;
    }
    Ok(())
}
