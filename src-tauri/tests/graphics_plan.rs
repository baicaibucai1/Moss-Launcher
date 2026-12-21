use launcher_core::{
    CancelToken, LoaderKind, LoaderRef,
    mod_compatibility::{ModCompatibilityContext, ModRuntimeEnvironment},
    mod_recommendation::{ModBatchItem, resolve_mod_batch_installation},
    modrinth::ModrinthClient,
};

#[test]
#[ignore = "queries the live Modrinth API for the graphics module versions"]
fn graphics_plan_without_installing() {
    let root = tempfile::tempdir().unwrap();
    let instance = root.path().join("instance");
    std::fs::create_dir_all(instance.join("mods")).unwrap();
    let env = ModRuntimeEnvironment::new(
        "graphics",
        Some("1.21.1".into()),
        Some(LoaderRef {
            kind: LoaderKind::NeoForge,
            version: "21.1.268".into(),
        }),
    )
    .with_java_major(Some(21));
    let client = ModrinthClient::official().unwrap();
    let batch = [("Hf3Qz2H3", "jWmuRsaI"), ("5XsC9NVt", "BBs14dQP")].map(|(id, version)| {
        let mut item = ModBatchItem::new(id, Some(version.to_owned()));
        item.include_alpha = true;
        item
    });
    for items in [&batch[..1], &batch[..]] {
        let plan = resolve_mod_batch_installation(
            "graphics",
            &instance,
            &root.path().join("cache"),
            &env,
            &ModCompatibilityContext::default(),
            items,
            &client,
            &CancelToken::new(),
            |_| {},
        )
        .unwrap();
        assert!(
            plan.blocking_issues().next().is_none(),
            "{:?}",
            plan.blocking_issues().collect::<Vec<_>>()
        );
        assert_eq!(plan.download_items.len(), items.len());
        for item in items {
            assert!(
                plan.download_items
                    .iter()
                    .any(|d| d.project_id == item.project_id
                        && Some(&d.version_id) == item.version_id.as_ref()
                        && d.sha512.is_some())
            );
        }
        assert_eq!(std::fs::read_dir(instance.join("mods")).unwrap().count(), 0);
    }
}
