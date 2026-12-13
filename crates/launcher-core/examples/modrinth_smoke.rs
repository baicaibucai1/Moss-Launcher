use launcher_core::modrinth::{
    ModrinthClient, ModrinthPlanOptions, ModrinthSearchQuery, ModrinthSide, ModrinthVersionFilter,
    ModrinthVersionType,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = ModrinthClient::official()?;
    let query = ModrinthSearchQuery::new("sodium")
        .game_version("1.21.1")
        .loader("fabric")
        .client_side(ModrinthSide::Required)
        .page(5, 0);
    let results = client.search(&query)?;
    println!(
        "hits={} total_hits={}",
        results.hits.len(),
        results.total_hits
    );
    for hit in results.hits.iter().take(3) {
        println!(
            "{}\t{}\t{}\t{}",
            hit.project_id, hit.slug, hit.title, hit.downloads
        );
    }

    let versions = client.versions(
        "AANobbMI",
        &ModrinthVersionFilter::new()
            .game_version("1.21.1")
            .loader("fabric"),
    )?;
    let version = versions
        .iter()
        .find(|version| version.version_type == ModrinthVersionType::Release)
        .ok_or("no compatible Sodium release")?;
    let plan = client.plan(
        &version.id,
        &ModrinthPlanOptions::new("1.21.1", "fabric"),
        None,
    )?;
    println!(
        "plan_primary={} required={} downloads={} bytes={} blocking={}",
        plan.primary
            .as_ref()
            .map(|entry| entry.name.as_str())
            .unwrap_or("<none>"),
        plan.required.len(),
        plan.download_items.len(),
        plan.total_bytes,
        plan.blocking_issues().count()
    );
    Ok(())
}
