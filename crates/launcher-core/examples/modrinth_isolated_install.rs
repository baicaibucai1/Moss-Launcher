use launcher_core::modrinth::{
    ModrinthClient, ModrinthDependencyType, ModrinthErrorCode, ModrinthInstallAuthorization,
    ModrinthInstallReport, ModrinthInstalledMods, ModrinthPlan, ModrinthPlanOptions,
    ModrinthReleasePolicy, ModrinthReplacementType, ModrinthSearchQuery, ModrinthVersionFilter,
    select_version,
};
use launcher_core::transaction::FileTransaction;
use launcher_core::{CancelToken, ManagedFileStore};
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Result<Self, Box<dyn Error>> {
        let path = std::env::temp_dir().join(format!(
            "mossbridge-live-modrinth-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn inspect_instance(root: &Path) -> Result<ModrinthInstalledMods, Box<dyn Error>> {
    FileTransaction::recover(root)?;
    let store = ManagedFileStore::load(root)?;
    Ok(ModrinthInstalledMods::inspect(
        root,
        &store,
        &CancelToken::new(),
    )?)
}

fn search_project(
    client: &ModrinthClient,
    query: &str,
    slug: &str,
) -> Result<String, Box<dyn Error>> {
    let results = client.search(
        &ModrinthSearchQuery::new(query)
            .game_version("1.21.1")
            .loader("neoforge")
            .page(10, 0),
    )?;
    results
        .hits
        .iter()
        .find(|hit| hit.slug.eq_ignore_ascii_case(slug))
        .map(|hit| hit.project_id.clone())
        .ok_or_else(|| format!("official Modrinth search did not return {slug}").into())
}

fn plan_for(
    client: &ModrinthClient,
    root: &Path,
    version_id: &str,
    options: &ModrinthPlanOptions,
) -> Result<ModrinthPlan, Box<dyn Error>> {
    let installed = inspect_instance(root)?;
    Ok(client.plan(version_id, options, Some(&installed))?)
}

fn authorization_for(plan: &ModrinthPlan) -> ModrinthInstallAuthorization {
    ModrinthInstallAuthorization {
        plan_token: Some(plan.plan_token.clone()),
        replacement_confirmations: plan.replacement_confirmations(),
    }
}

fn install_confirmed(
    client: &ModrinthClient,
    root: &Path,
    version_id: &str,
    options: &ModrinthPlanOptions,
) -> Result<(ModrinthPlan, ModrinthInstallReport), Box<dyn Error>> {
    let initial = plan_for(client, root, version_id, options)?;
    let replanned = plan_for(client, root, version_id, options)?;
    if initial.plan_token != replanned.plan_token {
        return Err("Modrinth plan changed between planning and confirmation".into());
    }
    if !replanned.replacements.is_empty() {
        let error = client
            .install_authorized(
                root,
                &replanned,
                &ModrinthInstallAuthorization::default(),
                &CancelToken::new(),
                |_| {},
            )
            .expect_err("unconfirmed replacement must be rejected");
        if error.code != ModrinthErrorCode::ReplacementConfirmationRequired {
            return Err(format!("unexpected unconfirmed error code: {:?}", error.code).into());
        }
    }
    let report = client.install_authorized(
        root,
        &replanned,
        &authorization_for(&replanned),
        &CancelToken::new(),
        |_| {},
    )?;
    Ok((replanned, report))
}

fn mod_files_for_project(root: &Path, project_id: &str) -> Vec<String> {
    let store = ManagedFileStore::load(root).expect("load ownership store");
    store
        .files
        .into_iter()
        .filter(|record| record.owner == format!("modrinth:{project_id}"))
        .map(|record| record.relative_path)
        .collect()
}

fn run() -> Result<(), Box<dyn Error>> {
    let client = ModrinthClient::official()?;
    let options = ModrinthPlanOptions::new("1.21.1", "neoforge")
        .release_policy(ModrinthReleasePolicy::release_only());
    let root = TempRoot::new()?;
    println!("isolated_root={}", root.path().display());

    let sodium_id = search_project(&client, "sodium", "sodium")?;
    let iris_id = search_project(&client, "iris", "iris")?;
    let entity_culling_id = search_project(&client, "entity culling", "entityculling")?;
    let ferrite_core_id = search_project(&client, "ferritecore", "ferrite-core")?;
    println!(
        "projects sodium={sodium_id} iris={iris_id} entity_culling={entity_culling_id} ferrite_core={ferrite_core_id}"
    );

    let filter = ModrinthVersionFilter::new()
        .game_version("1.21.1")
        .loader("neoforge");
    let sodium_versions = client.versions(&sodium_id, &filter)?;
    let sodium_0815 = sodium_versions
        .iter()
        .find(|version| version.version_number.contains("0.8.15"))
        .ok_or("official Sodium metadata has no 0.8.15 NeoForge 1.21.1 version")?;
    let sodium_0813 = sodium_versions
        .iter()
        .find(|version| version.version_number.contains("0.8.13"))
        .ok_or("official Sodium metadata has no 0.8.13 NeoForge 1.21.1 version")?;

    let (_, initial_report) = install_confirmed(&client, root.path(), &sodium_0815.id, &options)?;
    println!(
        "installed_sodium_0815 files={} bytes={}",
        initial_report.installed.len(),
        initial_report.bytes
    );

    let downgrade_plan = plan_for(&client, root.path(), &sodium_0813.id, &options)?;
    let downgrade = downgrade_plan
        .replacements
        .iter()
        .find(|replacement| replacement.project_id == sodium_id)
        .ok_or("Sodium downgrade did not produce replacement metadata")?;
    if downgrade.replacement_type != ModrinthReplacementType::Downgrade
        || !downgrade.reason.contains("降级")
    {
        return Err(format!(
            "expected downgrade classification, got {:?}: {}",
            downgrade.replacement_type, downgrade.reason
        )
        .into());
    }
    println!("sodium_downgrade_reason={}", downgrade.reason);
    let (_, downgrade_report) = install_confirmed(&client, root.path(), &sodium_0813.id, &options)?;
    println!(
        "downgraded_sodium files={} removed={:?}",
        downgrade_report.installed.len(),
        downgrade_report.removed_files
    );

    let upgrade_plan = plan_for(&client, root.path(), &sodium_0815.id, &options)?;
    let upgrade = upgrade_plan
        .replacements
        .iter()
        .find(|replacement| replacement.project_id == sodium_id)
        .ok_or("Sodium upgrade did not produce replacement metadata")?;
    if upgrade.replacement_type != ModrinthReplacementType::Upgrade {
        return Err(format!(
            "expected upgrade classification, got {:?}",
            upgrade.replacement_type
        )
        .into());
    }
    println!("sodium_upgrade_reason={}", upgrade.reason);
    install_confirmed(&client, root.path(), &sodium_0815.id, &options)?;

    let mut iris_versions = client.versions(&iris_id, &filter)?;
    iris_versions.sort_by(|left, right| right.date_published.cmp(&left.date_published));
    let iris_target = iris_versions
        .iter()
        .find(|version| {
            version.dependencies.iter().any(|dependency| {
                dependency.dependency_type == ModrinthDependencyType::Required
                    && dependency.project_id.as_deref() == Some(sodium_id.as_str())
                    && dependency
                        .version_id
                        .as_deref()
                        .is_some_and(|version_id| !version_id.eq_ignore_ascii_case(&sodium_0815.id))
            })
        })
        .ok_or("official Iris metadata has no version that pins a different Sodium version")?;
    let pinned_sodium_id = iris_target
        .dependencies
        .iter()
        .find(|dependency| {
            dependency.dependency_type == ModrinthDependencyType::Required
                && dependency.project_id.as_deref() == Some(sodium_id.as_str())
        })
        .and_then(|dependency| dependency.version_id.as_deref())
        .ok_or("Iris version did not declare a pinned Sodium version")?;
    let pinned_sodium = client.version(pinned_sodium_id)?;
    let iris_plan = plan_for(&client, root.path(), &iris_target.id, &options)?;
    let dependency_replacement = iris_plan
        .replacements
        .iter()
        .find(|replacement| replacement.project_id == sodium_id)
        .ok_or("Iris plan did not produce a Sodium dependency replacement")?;
    if dependency_replacement.replacement_type != ModrinthReplacementType::DependencyReplacement {
        return Err(format!(
            "expected dependency replacement, got {:?}",
            dependency_replacement.replacement_type
        )
        .into());
    }
    println!(
        "iris_target={} pinned_sodium={} reason={}",
        iris_target.version_number, pinned_sodium.version_number, dependency_replacement.reason
    );
    install_confirmed(&client, root.path(), &iris_target.id, &options)?;

    let entity_versions = client.versions(&entity_culling_id, &filter)?;
    let entity_target = select_version(
        &entity_versions,
        "1.21.1",
        "neoforge",
        ModrinthReleasePolicy::release_only(),
    )?;
    install_confirmed(&client, root.path(), &entity_target.version.id, &options)?;

    let ferrite_versions = client.versions(&ferrite_core_id, &filter)?;
    let ferrite_target = select_version(
        &ferrite_versions,
        "1.21.1",
        "neoforge",
        ModrinthReleasePolicy::release_only(),
    )?;
    install_confirmed(&client, root.path(), &ferrite_target.version.id, &options)?;

    let repeated_plan = plan_for(&client, root.path(), &entity_target.version.id, &options)?;
    if !repeated_plan.download_items.is_empty() || !repeated_plan.replacements.is_empty() {
        return Err("repeated installation of a healthy version was not a no-op".into());
    }

    let final_installed = inspect_instance(root.path())?;
    for (label, project_id, expected_version_id) in [
        ("sodium", sodium_id.as_str(), pinned_sodium_id),
        ("iris", iris_id.as_str(), iris_target.id.as_str()),
        (
            "entity_culling",
            entity_culling_id.as_str(),
            entity_target.version.id.as_str(),
        ),
        (
            "ferrite_core",
            ferrite_core_id.as_str(),
            ferrite_target.version.id.as_str(),
        ),
    ] {
        let files = mod_files_for_project(root.path(), project_id);
        if files.len() != 1 {
            return Err(format!("{label}: expected one owned file, got {files:?}").into());
        }
        let store = ManagedFileStore::load(root.path())?;
        let record = store
            .files
            .iter()
            .find(|record| record.owner == format!("modrinth:{project_id}"))
            .ok_or_else(|| format!("{label}: ownership record missing"))?;
        if record.source != format!("modrinth:{expected_version_id}") {
            return Err(format!(
                "{label}: expected version {expected_version_id}, got {}",
                record.source
            )
            .into());
        }
        if !Path::new(root.path()).join(&record.relative_path).is_file() {
            return Err(format!("{label}: owned file is missing").into());
        }
        let states = final_installed.project_states(project_id);
        if states.len() != 1
            || states[0].status != launcher_core::modrinth::ModrinthInstalledFileStatus::Healthy
        {
            return Err(format!("{label}: final inspection is not healthy: {states:?}").into());
        }
        println!(
            "verified {label} version={} file={}",
            expected_version_id, record.relative_path
        );
    }

    let rescan = launcher_core::mods::scan_instance_mods(root.path())?;
    println!(
        "live_modrinth_verification_ok installed_mods={} store_revision={}",
        rescan.mods.len(),
        ManagedFileStore::load(root.path())?.revision
    );
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("live Modrinth verification failed: {error:#}");
        std::process::exit(1);
    }
}
