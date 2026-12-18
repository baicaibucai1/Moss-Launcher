use launcher_core::LoaderRef;
use launcher_core::mod_compatibility::{
    ModCompatibilityContext, ModCompatibilityIssue, ModRuntimeEnvironment, analyze_instance_mods,
};
use launcher_core::mod_dependencies::ModEnvironment;
use launcher_core::mod_recommendation::{
    ModBatchItem, ModRecommendationRequest, RecommendationCompatibilityStatus,
    recommend_mod_versions, resolve_mod_batch_installation, resolve_mod_installation,
};
use launcher_core::modrinth::{
    ModrinthClient, ModrinthInstallAuthorization, ModrinthReleasePolicy, ModrinthSearchQuery,
};
use launcher_core::packs::LoaderKind;
use launcher_core::{CancelToken, ManagedFileStore};
use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Result<Self, Box<dyn Error>> {
        let path = std::env::temp_dir().join(format!(
            "mossbridge-live-recommendation-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        fs::create_dir_all(path.join("instance").join("mods"))?;
        Ok(Self(path))
    }

    fn game_root(&self) -> PathBuf {
        self.0.join("instance")
    }

    fn cache_root(&self) -> PathBuf {
        self.0.join("cache")
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn environment() -> ModRuntimeEnvironment {
    ModRuntimeEnvironment::new(
        "live-1.21.1-neoforge",
        Some("1.21.1".to_string()),
        Some(LoaderRef {
            kind: LoaderKind::NeoForge,
            version: "21.1.268".to_string(),
        }),
    )
    .with_java_major(Some(21))
    .with_side(ModEnvironment::Client)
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

fn request(
    root: &TempRoot,
    project_id: &str,
    release_policy: ModrinthReleasePolicy,
) -> ModRecommendationRequest {
    ModRecommendationRequest::new(
        "live-1.21.1-neoforge",
        root.game_root(),
        root.cache_root(),
        environment(),
        project_id,
    )
    .release_policy(release_policy)
    .limits(8, 6, 32)
}

fn mentions_sodium(issue: &ModCompatibilityIssue, sodium_project_id: &str) -> bool {
    issue.blocking
        && (issue.mod_id.eq_ignore_ascii_case("sodium")
            || issue.mod_id.eq_ignore_ascii_case(sodium_project_id)
            || issue.related_mod_id.as_deref().is_some_and(|id| {
                id.eq_ignore_ascii_case("sodium") || id.eq_ignore_ascii_case(sodium_project_id)
            })
            || issue
                .related_mod_name
                .as_deref()
                .is_some_and(|name| name.eq_ignore_ascii_case("sodium"))
            || issue.message.to_ascii_lowercase().contains("sodium")
            || issue
                .affected_files
                .iter()
                .any(|path| path.to_ascii_lowercase().contains("sodium")))
}

fn run_retain(
    client: &ModrinthClient,
    root: &TempRoot,
    sodium_project_id: &str,
    iris_project_id: &str,
) -> Result<(), Box<dyn Error>> {
    let filter = launcher_core::modrinth::ModrinthVersionFilter::new()
        .game_version("1.21.1")
        .loader("neoforge");
    let sodium_versions = client.versions(sodium_project_id, &filter)?;
    let sodium_0815 = sodium_versions
        .iter()
        .find(|version| version.version_number.contains("0.8.15"))
        .ok_or("official Sodium metadata has no 0.8.15 NeoForge 1.21.1 version")?;
    println!(
        "retain sodium_0815 version={} id={}",
        sodium_0815.version_number, sodium_0815.id
    );

    let cancel = CancelToken::new();
    let install = |request: ModRecommendationRequest, id: &str| -> Result<(), Box<dyn Error>> {
        let pinned = request.version_id(Some(id.to_owned())).limits(1, 6, 64);
        let resolved = resolve_mod_installation(&pinned, client, &cancel, |_| {})?;
        assert!(resolved.installable, "{:?}", resolved.blocking_issues);
        let plan = resolved.plan.as_ref().ok_or("missing pinned plan")?;
        assert_eq!(
            plan.primary.as_ref().map(|e| e.version_id.as_str()),
            Some(id)
        );
        assert!(plan.replacements.is_empty());
        assert_eq!(plan.download_items.len(), 1);
        let auth = ModrinthInstallAuthorization {
            plan_token: Some(plan.plan_token.clone()),
            replacement_confirmations: vec![],
        };
        let report = client
            .install_authorized(&root.game_root(), plan, &auth, &cancel, |_| {})
            .map_err(|error| anyhow::anyhow!(error.message))?;
        assert_eq!(report.installed.len(), 1);
        Ok(())
    };
    install(
        request(
            root,
            sodium_project_id,
            ModrinthReleasePolicy::release_only(),
        ),
        &sodium_0815.id,
    )?;
    let iris = request(
        root,
        iris_project_id,
        ModrinthReleasePolicy::release_only().with_beta(),
    )
    .limits(10, 6, 64);
    let report = recommend_mod_versions(&iris, client, &cancel, |_| {})?;
    let old = report
        .candidates
        .iter()
        .find(|v| v.version_number.starts_with("1.8.12+"))
        .ok_or("missing Iris 1.8.12")?;
    assert_eq!(
        old.compatibility_status,
        RecommendationCompatibilityStatus::Incompatible
    );
    assert!(
        !old.installable
            && old
                .blocking_issues
                .iter()
                .chain(&old.conflicts)
                .any(|issue| mentions_sodium(issue, sodium_project_id))
    );
    let recommended = report
        .candidates
        .iter()
        .find(|v| v.recommended)
        .ok_or("no recommendation")?;
    assert!(
        recommended.version_number.starts_with("1.8.14-beta.1+"),
        "{:?}",
        recommended.version_number
    );
    assert!(recommended.installable && recommended.replacements.is_empty());
    assert!(
        recommended
            .satisfied_dependencies
            .iter()
            .any(|entry| entry.version_id == sodium_0815.id)
    );
    println!(
        "reverse_conflict={} recommended={} keep={}",
        old.version_number, recommended.version_number, sodium_0815.version_number
    );
    install(iris, &recommended.version_id)?;
    let store = ManagedFileStore::load(&root.game_root())?;
    for (project, id) in [
        (sodium_project_id, &sodium_0815.id),
        (iris_project_id, &recommended.version_id),
    ] {
        let records = store
            .files
            .iter()
            .filter(|r| r.owner == format!("modrinth:{project}"))
            .collect::<Vec<_>>();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].source, format!("modrinth:{id}"));
    }
    let scan = analyze_instance_mods(
        &root.game_root(),
        &environment(),
        &ModCompatibilityContext::default(),
    )?;
    assert!(!scan.has_blocking_issues(), "{:?}", scan.issues);
    println!(
        "retain_ok blocking=0 warnings={}",
        scan.warning_count + scan.unknown_count
    );
    Ok(())
}

fn run() -> Result<(), Box<dyn Error>> {
    let client = ModrinthClient::official()?;
    let root = TempRoot::new()?;
    if std::env::args().any(|arg| arg == "--retain") {
        let sodium_project_id = search_project(&client, "Sodium", "sodium")?;
        let iris_project_id = search_project(&client, "Iris", "iris")?;
        println!("project Sodium={sodium_project_id}");
        println!("project Iris={iris_project_id}");
        return run_retain(&client, &root, &sodium_project_id, &iris_project_id);
    }
    let projects = [
        ("Sodium", "sodium", "sodium"),
        ("Iris", "iris", "iris"),
        ("Entity Culling", "entity culling", "entityculling"),
        ("FerriteCore", "ferrite", "ferrite-core"),
    ];
    let mut ids = Vec::new();
    for (label, query, slug) in projects {
        let project_id = search_project(&client, query, slug)?;
        println!("project {label}={project_id}");
        ids.push((label, project_id));
    }

    if std::env::args().any(|arg| arg == "--batch") {
        let mut items = Vec::new();
        let filter = launcher_core::modrinth::ModrinthVersionFilter::new()
            .game_version("1.21.1")
            .loader("neoforge");
        for (label, project) in &ids {
            let versions = client.versions(project, &filter)?;
            let version = versions
                .iter()
                .find(|v| match *label {
                    "Sodium" => v.version_number.contains("0.8.13"),
                    "Iris" => v.version_number.starts_with("1.8.8+"),
                    _ => v.version_type == launcher_core::modrinth::ModrinthVersionType::Release,
                })
                .ok_or("missing test version")?;
            println!("{label} {}", version.version_number);
            items.push(ModBatchItem::new(project, Some(version.id.clone())));
        }
        let resolve = || {
            resolve_mod_batch_installation(
                "live-1.21.1-neoforge",
                &root.game_root(),
                &root.cache_root(),
                &environment(),
                &ModCompatibilityContext::default(),
                &items,
                &client,
                &CancelToken::new(),
                |_| {},
            )
            .map_err(|e| anyhow::anyhow!(e.message))
        };
        let plan = resolve()?;
        if !plan.is_installable() {
            return Err(format!(
                "batch rejected: {:?}",
                plan.blocking_issues().collect::<Vec<_>>()
            )
            .into());
        }
        assert_eq!(fs::read_dir(root.game_root().join("mods"))?.count(), 0);
        let checked = resolve()?;
        let auth = ModrinthInstallAuthorization {
            plan_token: Some(plan.plan_token),
            replacement_confirmations: vec![],
        };
        let report = client
            .install_authorized(
                &root.game_root(),
                &checked,
                &auth,
                &CancelToken::new(),
                |_| {},
            )
            .map_err(|e| anyhow::anyhow!(e.message))?;
        let scan = analyze_instance_mods(
            &root.game_root(),
            &environment(),
            &ModCompatibilityContext::default(),
        )?;
        assert!(!scan.has_blocking_issues(), "{:?}", scan.issues);
        assert_eq!(scan.total_mods, 4);
        assert_eq!(report.installed.len(), 4);
        println!(
            "batch_ok mods={} errors={} warnings={}",
            scan.total_mods, scan.error_count, scan.warning_count
        );
        return Ok(());
    }
    for (label, project_id) in ids {
        let recommendation_request =
            request(&root, &project_id, ModrinthReleasePolicy::release_only());
        let report = recommend_mod_versions(
            &recommendation_request,
            &client,
            &CancelToken::new(),
            |_| {},
        )?;
        println!(
            "recommend {label}: recommended={:?} from_cache={} stale={}",
            report.recommended_version_id, report.from_cache, report.stale
        );
        for candidate in &report.candidates {
            println!(
                "  candidate {label} id={} version={} display={} raw={:?} status={} installable={} required_deps={} replacements={} blocking={}",
                candidate.version_id,
                candidate.version_number,
                candidate.display_version,
                candidate.raw_version,
                candidate.compatibility_status.as_str(),
                candidate.installable,
                candidate.required_dependencies.len(),
                candidate.replacements.len(),
                candidate.blocking_issues.len()
            );
            if candidate.compatibility_status == RecommendationCompatibilityStatus::Incompatible
                && let Some(issue) = candidate.blocking_issues.first()
            {
                println!("    reason={}", issue.message);
            }
        }
        let resolved = resolve_mod_installation(
            &recommendation_request,
            &client,
            &CancelToken::new(),
            |_| {},
        )?;
        if !resolved.installable {
            let reason = resolved
                .selected
                .as_ref()
                .map(|candidate| candidate.recommendation_reason.as_str())
                .unwrap_or("没有可安装的兼容版本");
            return Err(format!("{label}: pre-install block: {reason}").into());
        }
        let plan = resolved
            .plan
            .as_ref()
            .ok_or("installable result lacks a plan")?;
        println!(
            "selected {label}: {} changes={:?}",
            plan.primary.as_ref().unwrap().version_number,
            plan.replacements
                .iter()
                .map(|r| &r.target_version_number)
                .collect::<Vec<_>>()
        );
        let before = analyze_instance_mods(
            &root.game_root(),
            &environment(),
            &ModCompatibilityContext::default(),
        )?;
        let authorization = ModrinthInstallAuthorization {
            plan_token: Some(plan.plan_token.clone()),
            replacement_confirmations: plan.replacement_confirmations(),
        };
        let install_report = client
            .install_authorized(
                &root.game_root(),
                plan,
                &authorization,
                &CancelToken::new(),
                |_| {},
            )
            .map_err(|error| anyhow::anyhow!(error.message))?;
        let after = analyze_instance_mods(
            &root.game_root(),
            &environment(),
            &ModCompatibilityContext::default(),
        )?;
        let introduced_blocking = after.issues.iter().filter(|issue| issue.blocking).count();
        if introduced_blocking > before.issues.iter().filter(|issue| issue.blocking).count() {
            return Err(format!(
                "{label}: recommended installation introduced new blocking issues: {:?}",
                after
                    .issues
                    .iter()
                    .filter(|issue| issue.blocking)
                    .collect::<Vec<_>>()
            )
            .into());
        }
        println!(
            "installed {label}: files={} replacements={} blocking={} warnings={}",
            install_report.installed.len(),
            install_report.replaced.len(),
            after.issues.iter().filter(|issue| issue.blocking).count(),
            after.issues.iter().filter(|issue| !issue.blocking).count()
        );
    }
    let store = ManagedFileStore::load(&root.game_root())?;
    let final_report = analyze_instance_mods(
        &root.game_root(),
        &environment(),
        &ModCompatibilityContext::default(),
    )?;
    if final_report.has_blocking_issues() {
        return Err(format!(
            "final scan has blocking issues: {:?}",
            final_report
                .issues
                .iter()
                .filter(|issue| issue.blocking)
                .collect::<Vec<_>>()
        )
        .into());
    }
    println!(
        "live_recommendation_validation_ok static_only=true installed_mods={} owned_files={} blocking={} warnings={}",
        final_report.total_mods,
        store.files.len(),
        final_report.error_count,
        final_report.warning_count + final_report.unknown_count
    );
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("live recommendation verification failed: {error:#}");
        std::process::exit(1);
    }
}
