use super::*;

pub(super) fn installer_java(
    state: &AppState,
    instance: &crate::instances::ActiveInstance,
    cancel: &CancelToken,
    mut emit: impl FnMut(&str, String),
    progress: impl FnMut(u64, u64),
) -> anyhow::Result<Option<PathBuf>> {
    if !matches!(
        instance.loader.as_ref().map(|l| l.kind),
        Some(LoaderKind::NeoForge | LoaderKind::Forge)
    ) {
        return Ok(None);
    }
    let needed = crate::commands::selected_instance_java_major(state, instance).or_else(|err| {
        // A damaged local profile is exactly what this repair will replace.
        instance
            .minecraft_version
            .as_deref()
            .and_then(launcher_core::java::default_java_major_for_minecraft)
            .ok_or(err)
    })?;
    let err = match crate::commands::resolve_instance_java_for_major(state, instance, needed) {
        Ok(runtime) => return Ok(Some(runtime.path)),
        Err(err) => err,
    };
    cancel.check()?;
    if instance.java.path.is_some() || instance.java.major.is_some_and(|v| v != 0 && v != needed) {
        return Err(err.context(format!(
            "请在实例管理中检查手动配置的 Java，目标版本需要 Java {needed}"
        )));
    }
    if !cfg!(all(windows, target_arch = "x86_64")) || !(8..=25).contains(&needed) {
        return Err(err.context(format!("请先在运行环境中配置 Java {needed}")));
    }
    emit(
        "java-runtime",
        format!("未找到兼容环境，正在准备便携 Java {needed}"),
    );
    let runtime =
        launcher_core::install_temurin_jre_with_control(&state.java_root, needed, cancel, progress)
            .with_context(|| format!("便携 Java {needed} 未就绪，可在设置中检查运行环境"))?;
    anyhow::ensure!(runtime.major == needed, "下载的 Java 版本不匹配");
    emit("checking", format!("已匹配 Java {needed}，继续安装游戏"));
    Ok(Some(runtime.path))
}
