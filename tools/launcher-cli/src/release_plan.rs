use anyhow::{Context, Result, bail, ensure};
use launcher_core::server_release::plan_server_release;
use launcher_core::{ManagedFileStore, UpdateChange, UpdatePlan, is_link_or_reparse};
use mossbridge_protocol::v2::release::MAX_RELEASE_BYTES;
use mossbridge_protocol::v2::{ReleaseRef, validate_server_id};
use serde_json::{Value, json};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

const USAGE: &str = "usage: launcher-cli server release-plan \
--manifest <local-file> --root <game-dir> --expect-server-id <uuid> \
--channel <channel> --revision <sha256> [--json]";

struct Options {
    manifest: String,
    root: String,
    server_id: String,
    channel: String,
    revision: String,
    json: bool,
}

pub fn run(args: &[String]) -> Result<()> {
    let options = parse_options(args).context(USAGE)?;
    validate_server_id(&options.server_id).context("invalid --expect-server-id")?;
    let reference = ReleaseRef {
        channel: options.channel.clone(),
        revision: options.revision.clone(),
    };
    reference
        .validate()
        .context("invalid --channel or --revision")?;

    reject_network_share(&options.manifest)?;
    reject_network_share(&options.root)?;
    let manifest = absolute_local_file(&options.manifest)?;
    let root = absolute_local_directory(&options.root)?;
    let bytes = read_manifest_limited(&manifest)?;

    let store = ManagedFileStore::snapshot(&root)
        .map_err(|error| redact_error(error, &options, &manifest, &root))
        .context("read managed file snapshot")?;
    let plan = plan_server_release(&options.server_id, &reference, &bytes, &root, &store, None)
        .map_err(|error| redact_error(error, &options, &manifest, &root))
        .context("create read-only release preview")?;

    let result = json!({
        "owner": plan.owner,
        "channel": plan.reference.channel,
        "revision": plan.reference.revision,
        "hasChanges": plan.has_changes(),
        "needsReview": plan.needs_review(),
        "counts": counts_json(&plan.update),
    });
    if options.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({ "ok": true, "result": result }))
                .context("serialize JSON output")?
        );
        return Ok(());
    }

    println!(
        "Release preview: {} @ {}",
        plan.reference.channel, plan.reference.revision
    );
    println!("Owner: {}", plan.owner);
    println!(
        "Changes: added {}, changed {}, deleted {}, userModified {}, extra {}, conflict {}, unchanged {}",
        plan.update.count(UpdateChange::Added),
        plan.update.count(UpdateChange::Changed),
        plan.update.count(UpdateChange::Deleted),
        plan.update.count(UpdateChange::UserModified),
        plan.update.count(UpdateChange::Extra),
        plan.update.count(UpdateChange::Conflict),
        plan.update.count(UpdateChange::Unchanged),
    );
    println!(
        "hasChanges={} needsReview={}",
        plan.has_changes(),
        plan.needs_review()
    );
    for entry in plan
        .update
        .entries
        .iter()
        .filter(|entry| entry.change != UpdateChange::Unchanged)
        .take(100)
    {
        println!(
            "  {}: {} ({})",
            change_label(entry.change),
            entry.relative_path,
            entry.reason
        );
    }
    let remaining = plan
        .update
        .entries
        .iter()
        .filter(|entry| entry.change != UpdateChange::Unchanged)
        .count()
        .saturating_sub(100);
    if remaining > 0 {
        println!("  ... and {remaining} more operations");
    }
    println!("Read-only preview; no files were written.");
    Ok(())
}

fn parse_options(args: &[String]) -> Result<Options> {
    let mut manifest = None;
    let mut root = None;
    let mut server_id = None;
    let mut channel = None;
    let mut revision = None;
    let mut json = None;
    let mut index = 0;
    while index < args.len() {
        let argument = &args[index];
        let Some(option) = argument.strip_prefix("--") else {
            bail!("unexpected positional argument");
        };
        let (key, inline) = match option.split_once('=') {
            Some((key, value)) => (key, Some(value.to_owned())),
            None => (option, None),
        };
        if key == "json" {
            ensure!(json.is_none(), "duplicate --json");
            json = Some(match inline.as_deref() {
                None => true,
                Some("true") => true,
                Some("false") => false,
                Some(_) => bail!("--json must be true or false"),
            });
            index += 1;
            continue;
        }

        let slot = match key {
            "manifest" => &mut manifest,
            "root" => &mut root,
            "expect-server-id" => &mut server_id,
            "channel" => &mut channel,
            "revision" => &mut revision,
            _ => bail!("unknown release-plan option --{key}"),
        };
        ensure!(slot.is_none(), "duplicate --{key}");
        let value = match inline {
            Some(value) => value,
            None => {
                index += 1;
                args.get(index)
                    .filter(|value| !value.starts_with("--"))
                    .cloned()
                    .with_context(|| format!("missing value for --{key}"))?
            }
        };
        ensure!(!value.is_empty(), "empty value for --{key}");
        ensure!(!value.starts_with("--"), "invalid value for --{key}");
        *slot = Some(value);
        index += 1;
    }

    Ok(Options {
        manifest: required(manifest, "--manifest")?,
        root: required(root, "--root")?,
        server_id: required(server_id, "--expect-server-id")?,
        channel: required(channel, "--channel")?,
        revision: required(revision, "--revision")?,
        json: json.unwrap_or(false),
    })
}

fn required(value: Option<String>, name: &str) -> Result<String> {
    value.with_context(|| format!("missing required {name}"))
}

fn absolute_local_file(value: &str) -> Result<PathBuf> {
    let path = validate_local_path(value, false)?;
    let metadata = fs::symlink_metadata(&path).context("inspect local manifest")?;
    ensure!(
        metadata.is_file() && !is_link_or_reparse(&metadata),
        "release manifest is not a regular file"
    );
    Ok(path)
}

fn absolute_local_directory(value: &str) -> Result<PathBuf> {
    let path = validate_local_path(value, true)?;
    let metadata = fs::symlink_metadata(&path).context("inspect local game directory")?;
    ensure!(
        metadata.is_dir() && !is_link_or_reparse(&metadata),
        "release target is not a regular directory"
    );
    Ok(path)
}

fn validate_local_path(value: &str, expect_directory: bool) -> Result<PathBuf> {
    ensure!(!value.is_empty(), "local path is empty");
    let lower = value.to_ascii_lowercase();
    ensure!(
        !value.contains("://")
            && !lower.starts_with("http:")
            && !lower.starts_with("https:")
            && !lower.starts_with("file:"),
        "URLs are not accepted; provide an explicit local path"
    );
    let input = Path::new(value);
    ensure!(
        !input
            .components()
            .any(|component| matches!(component, Component::ParentDir)),
        "parent-directory components are not allowed"
    );
    let absolute = std::path::absolute(input).context("resolve local path")?;
    let metadata = fs::symlink_metadata(&absolute).context("inspect local path")?;
    for ancestor in absolute.ancestors() {
        let metadata = fs::symlink_metadata(ancestor).context("inspect local path parent")?;
        ensure!(
            !is_link_or_reparse(&metadata),
            "local path contains a link or reparse point"
        );
    }
    if expect_directory {
        ensure!(metadata.is_dir(), "local path is not a directory");
    }
    Ok(absolute)
}

fn reject_network_share(value: &str) -> Result<()> {
    let lower = value.to_ascii_lowercase();
    ensure!(
        !value.trim_start().starts_with("//")
            && !lower.starts_with("\\\\")
            && !lower.starts_with("http:")
            && !lower.starts_with("https:")
            && !lower.starts_with("file:"),
        "network and URL paths are not accepted"
    );
    #[cfg(windows)]
    {
        use std::path::Prefix;
        if let Some(Component::Prefix(prefix)) = Path::new(value).components().next() {
            ensure!(
                !matches!(prefix.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..)),
                "network share paths are not accepted"
            );
        }
    }
    Ok(())
}

fn read_manifest_limited(path: &Path) -> Result<Vec<u8>> {
    let metadata = fs::symlink_metadata(path).context("inspect release manifest")?;
    ensure!(
        metadata.is_file() && !is_link_or_reparse(&metadata),
        "release manifest is not a regular file"
    );
    ensure!(
        metadata.len() <= MAX_RELEASE_BYTES as u64,
        "release manifest exceeds 2 MiB"
    );
    let mut bytes = Vec::new();
    File::open(path)
        .context("open release manifest")?
        .take(MAX_RELEASE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .context("read release manifest")?;
    ensure!(
        bytes.len() <= MAX_RELEASE_BYTES,
        "release manifest exceeds 2 MiB"
    );
    Ok(bytes)
}

fn counts_json(update: &UpdatePlan) -> Value {
    json!({
        "added": update.count(UpdateChange::Added),
        "changed": update.count(UpdateChange::Changed),
        "deleted": update.count(UpdateChange::Deleted),
        "userModified": update.count(UpdateChange::UserModified),
        "extra": update.count(UpdateChange::Extra),
        "conflict": update.count(UpdateChange::Conflict),
        "unchanged": update.count(UpdateChange::Unchanged),
    })
}

fn change_label(change: UpdateChange) -> &'static str {
    match change {
        UpdateChange::Added => "added",
        UpdateChange::Changed => "changed",
        UpdateChange::Deleted => "deleted",
        UpdateChange::UserModified => "userModified",
        UpdateChange::Extra => "extra",
        UpdateChange::Conflict => "conflict",
        UpdateChange::Unchanged => "unchanged",
    }
}

fn redact_error(
    error: anyhow::Error,
    options: &Options,
    manifest: &Path,
    root: &Path,
) -> anyhow::Error {
    let mut message = format!("{error:#}");
    let replacements = [
        (options.manifest.clone(), "<manifest>"),
        (options.root.clone(), "<root>"),
        (manifest.to_string_lossy().into_owned(), "<manifest>"),
        (root.to_string_lossy().into_owned(), "<root>"),
    ];
    for (value, replacement) in replacements {
        if !value.is_empty() {
            message = message.replace(&value, replacement);
        }
    }
    anyhow::anyhow!(message)
}
