use crate::process::hide_console_window;
use anyhow::{Context, Result, bail};
use std::env;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const MAX_SCAN_DEPTH: usize = 6;
const JAVA_VERSION_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_JAVA_VERSION_OUTPUT: usize = 64 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JavaRuntime {
    pub path: PathBuf,
    pub version: String,
    pub major: u32,
}

/// Managed runtimes live below one `runtime` directory. Accepting an already
/// managed runtime root prevents accidental `runtime/runtime` nesting.
pub fn managed_runtime_root(base: &Path) -> PathBuf {
    if base
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("runtime"))
    {
        base.to_path_buf()
    } else {
        base.join("runtime")
    }
}

pub fn managed_runtime_home(base: &Path, major: u32) -> PathBuf {
    managed_runtime_root(base).join(format!("temurin-{major}"))
}

/// Previous builds placed Temurin directly under the Java base directory.
/// Keep those directories discoverable without moving or deleting them.
pub fn legacy_managed_runtime_home(base: &Path, major: u32) -> PathBuf {
    base.join(format!("temurin-{major}"))
}

/// Only the managed runtime directory and explicit direct legacy
/// `temurin-*` directories are returned. Never add a whole game-instance root.
pub fn managed_java_search_roots(base: &Path) -> Vec<PathBuf> {
    let runtime_root = managed_runtime_root(base);
    let mut roots = vec![runtime_root.clone()];
    if runtime_root != base
        && let Ok(entries) = std::fs::read_dir(base)
    {
        let mut legacy = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !name
                .get(..8)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("temurin-"))
            {
                continue;
            }
            let Ok(metadata) = std::fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if metadata.is_dir() && !crate::paths::is_link_or_reparse(&metadata) {
                legacy.push(entry.path());
            }
        }
        legacy.sort();
        roots.extend(legacy);
    }
    deduplicate_paths(roots)
}

pub fn detect_java(additional_roots: &[PathBuf], minimum_major: u32) -> Result<JavaRuntime> {
    let mut rejected = Vec::new();

    for candidate in priority_candidates(additional_roots) {
        if let Some(runtime) = try_candidate(&candidate, minimum_major, &mut rejected) {
            return Ok(runtime);
        }
    }
    for candidate in system_candidates() {
        if let Some(runtime) = try_candidate(&candidate, minimum_major, &mut rejected) {
            return Ok(runtime);
        }
    }

    let detail = if rejected.is_empty() {
        "no java executable was found".to_string()
    } else {
        rejected.join("; ")
    };
    bail!("Java {minimum_major}+ was not found ({detail})")
}

fn try_candidate(
    candidate: &Path,
    minimum_major: u32,
    rejected: &mut Vec<String>,
) -> Option<JavaRuntime> {
    if !candidate.is_file() {
        return None;
    }

    match inspect_java(candidate) {
        Ok(runtime) if runtime.major >= minimum_major => Some(runtime),
        Ok(runtime) => {
            rejected.push(format!(
                "{} uses Java {}, need {minimum_major}+",
                runtime.path.display(),
                runtime.major
            ));
            None
        }
        Err(error) => {
            rejected.push(format!("{}: {error:#}", candidate.display()));
            None
        }
    }
}

pub fn inspect_java(path: &Path) -> Result<JavaRuntime> {
    let mut command = Command::new(path);
    command
        .arg("-version")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    hide_console_window(&mut command);
    let mut child = command
        .spawn()
        .with_context(|| format!("run {} -version", path.display()))?;
    let started = Instant::now();
    loop {
        if child
            .try_wait()
            .with_context(|| format!("wait for {} -version", path.display()))?
            .is_some()
        {
            break;
        }
        if started.elapsed() >= JAVA_VERSION_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "{} -version timed out after {} seconds",
                path.display(),
                JAVA_VERSION_TIMEOUT.as_secs()
            );
        }
        thread::sleep(Duration::from_millis(50));
    }
    let output = child
        .wait_with_output()
        .with_context(|| format!("collect {} -version output", path.display()))?;
    if output.stdout.len() + output.stderr.len() > MAX_JAVA_VERSION_OUTPUT {
        bail!("{} -version produced too much output", path.display());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let text = if stderr.trim().is_empty() {
        stdout.as_ref()
    } else {
        stderr.as_ref()
    };
    let (version, major) = parse_java_version(text)
        .with_context(|| format!("parse Java version from {}", path.display()))?;

    if !output.status.success() {
        bail!("{} -version exited with {}", path.display(), output.status);
    }

    Ok(JavaRuntime {
        path: path.to_path_buf(),
        version,
        major,
    })
}

pub fn find_java(
    additional_roots: &[PathBuf],
    preferred_major: Option<u32>,
) -> Option<JavaRuntime> {
    let priority = priority_candidates(additional_roots);
    if preferred_major.is_some() {
        return choose_java(priority, preferred_major, inspect_java)
            .or_else(|| choose_java(system_candidates(), preferred_major, inspect_java));
    }
    // Without an exact requirement we still need the newest available runtime.
    let mut all = priority;
    all.extend(system_candidates());
    choose_java(all, None, inspect_java)
}

/// Candidates for explicit selection. This never runs a path supplied by a client.
pub fn selectable_java_paths(additional_roots: &[PathBuf], game_dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut candidates = priority_candidates(additional_roots);
    candidates.extend(system_candidates());
    filter_selectable(candidates, game_dirs)
}

fn filter_selectable(candidates: Vec<PathBuf>, game_dirs: &[PathBuf]) -> Vec<PathBuf> {
    let excluded: Vec<_> = game_dirs
        .iter()
        .map(|p| dunce::canonicalize(p).unwrap_or_else(|_| p.clone()))
        .collect();
    let mut paths = Vec::new();
    for candidate in candidates {
        if !candidate.is_absolute() || !candidate.is_file() {
            continue;
        }
        let Ok(path) = dunce::canonicalize(candidate) else {
            continue;
        };
        if path.to_str().is_none()
            || !path
                .file_name()
                .is_some_and(|v| v.eq_ignore_ascii_case(java_executable()))
            || excluded.iter().any(|root| path.starts_with(root))
            || paths.contains(&path)
        {
            continue;
        }
        #[cfg(windows)]
        if path.to_string_lossy().starts_with(r"\\") {
            continue;
        }
        paths.push(path);
        if paths.len() == 32 {
            break;
        }
    }
    paths
}

#[cfg(test)]
#[test]
fn selectable_java_excludes_instance_files_aliases_and_non_java_programs() {
    let temp = tempfile::tempdir().unwrap();
    let game = temp.path().join("game");
    std::fs::create_dir(&game).unwrap();
    let java = temp.path().join(java_executable());
    let embedded = game.join(java_executable());
    let other = temp.path().join("other.exe");
    for path in [&java, &embedded, &other] {
        std::fs::write(path, b"never executed").unwrap();
    }
    let paths = filter_selectable(
        vec![embedded, other, java.clone(), java.clone(), "java".into()],
        &[game],
    );
    assert_eq!(paths, [dunce::canonicalize(java).unwrap()]);
}

pub fn find_managed_java(base: &Path, preferred_major: Option<u32>) -> Option<JavaRuntime> {
    let mut candidates = Vec::new();
    for root in managed_java_search_roots(base) {
        find_java_recursive(&root, 0, &mut candidates);
    }
    choose_java(candidates, preferred_major, inspect_java)
}

/// Central fallback policy for old release metadata that did not declare
/// `javaVersion`. Snapshots and other non-numeric IDs deliberately return None.
pub fn default_java_major_for_minecraft(version_id: &str) -> Option<u32> {
    let mut parts = version_id.split('.');
    if parts.next()? != "1" {
        return None;
    }
    let minor = parts.next()?.parse::<u32>().ok()?;
    let patch = match parts.next() {
        Some(value) => value.parse::<u32>().ok()?,
        None => 0,
    };
    if parts.next().is_some() {
        return None;
    }
    Some(if minor > 20 || (minor == 20 && patch >= 5) {
        21
    } else if minor >= 18 {
        17
    } else if minor == 17 {
        16
    } else {
        8
    })
}

pub fn resolve_java_major(version_id: &str, declared: Option<u32>) -> Option<u32> {
    declared
        .filter(|major| *major > 0)
        .or_else(|| default_java_major_for_minecraft(version_id))
}

fn choose_java<F>(
    candidates: Vec<PathBuf>,
    preferred_major: Option<u32>,
    inspect: F,
) -> Option<JavaRuntime>
where
    F: Fn(&Path) -> Result<JavaRuntime>,
{
    let mut runtimes = deduplicate_paths(candidates)
        .into_iter()
        .filter_map(|candidate| inspect(&candidate).ok());
    match preferred_major {
        Some(required) => runtimes.find(|runtime| runtime.major == required),
        None => runtimes.min_by_key(|runtime| std::cmp::Reverse(runtime.major)),
    }
}

fn priority_candidates(additional_roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut candidates = Vec::new();

    if let Some(explicit) =
        env::var_os("MOSSBRIDGE_JAVA").or_else(|| env::var_os("MC_LAUNCHER_JAVA"))
    {
        let explicit = PathBuf::from(explicit);
        candidates.push(if explicit.is_dir() {
            explicit.join("bin").join(java_executable())
        } else {
            explicit
        });
    }

    // Managed runtimes live outside game instances so modpack overrides cannot
    // place an executable in the Java discovery path.
    for root in additional_roots {
        find_java_recursive(root, 0, &mut candidates);
    }

    deduplicate_paths(candidates)
}

fn system_candidates() -> Vec<PathBuf> {
    let mut candidates = Vec::new();

    if let Some(java_home) = env::var_os("JAVA_HOME") {
        candidates.push(PathBuf::from(java_home).join("bin").join(java_executable()));
    }

    #[cfg(windows)]
    {
        for java_home in registry_java_homes() {
            candidates.push(java_home.join("bin").join(java_executable()));
        }
        for root in common_java_roots() {
            find_java_recursive(&root, 0, &mut candidates);
        }
    }

    if let Some(path) = env::var_os("PATH") {
        for directory in env::split_paths(&path) {
            candidates.push(directory.join(java_executable()));
        }
    }

    deduplicate_paths(candidates)
}

fn find_java_recursive(directory: &Path, depth: usize, found: &mut Vec<PathBuf>) {
    if depth > MAX_SCAN_DEPTH {
        return;
    }
    if let Ok(metadata) = std::fs::symlink_metadata(directory)
        && (!metadata.is_dir() || crate::paths::is_link_or_reparse(&metadata))
    {
        return;
    }

    let direct = directory.join("bin").join(java_executable());
    if direct.is_file() {
        found.push(direct);
        return;
    }

    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    let mut directories = Vec::new();

    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if file_type.is_dir() && !crate::paths::is_link_or_reparse(&metadata) {
            directories.push(path);
        } else if file_type.is_file()
            && !crate::paths::is_link_or_reparse(&metadata)
            && path.file_name().and_then(|name| name.to_str()) == Some(java_executable())
        {
            found.push(path);
        }
    }

    directories.sort();
    for directory in directories {
        find_java_recursive(&directory, depth + 1, found);
    }
}

#[cfg(windows)]
const JAVA_REGISTRY_KEYS: &[&str] = &[
    // Keep recursive queries confined to Java vendors. General software trees
    // can take minutes to enumerate and contain unrelated user settings.
    r"HKLM\SOFTWARE\JavaSoft",
    r"HKLM\SOFTWARE\Eclipse Adoptium",
    r"HKLM\SOFTWARE\Microsoft\JDK",
    r"HKLM\SOFTWARE\WOW6432Node\JavaSoft",
    r"HKLM\SOFTWARE\WOW6432Node\Eclipse Adoptium",
    r"HKCU\SOFTWARE\JavaSoft",
    r"HKCU\SOFTWARE\Eclipse Adoptium",
    r"HKCU\SOFTWARE\Microsoft\JDK",
];

#[cfg(windows)]
fn registry_java_homes() -> Vec<PathBuf> {
    let mut homes = Vec::new();
    for key in JAVA_REGISTRY_KEYS {
        let mut command = Command::new("reg");
        command.args(["query", key, "/s"]);
        hide_console_window(&mut command);
        let Ok(output) = command.output() else {
            continue;
        };
        if !output.status.success() {
            continue;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        homes.extend(parse_registry_java_homes(&text));
    }

    deduplicate_paths(homes)
}

#[cfg(windows)]
fn parse_registry_java_homes(output: &str) -> Vec<PathBuf> {
    let mut homes = Vec::new();
    for line in output.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with("HKEY_") {
            continue;
        }
        let Some(marker) = line.find("REG_EXPAND_SZ").or_else(|| line.find("REG_SZ")) else {
            continue;
        };
        let field = line[..marker].trim();
        if !["JavaHome", "Path", "InstallationPath"]
            .iter()
            .any(|name| field.eq_ignore_ascii_case(name))
        {
            continue;
        }
        let marker_len = if line[marker..].starts_with("REG_EXPAND_SZ") {
            "REG_EXPAND_SZ".len()
        } else {
            "REG_SZ".len()
        };
        let value = line[marker + marker_len..].trim();
        if value.is_empty() {
            continue;
        }
        let home = PathBuf::from(expand_windows_environment(value));
        if home.join("bin").join(java_executable()).is_file() {
            homes.push(home);
        }
    }
    homes
}

#[cfg(windows)]
fn common_java_roots() -> Vec<PathBuf> {
    const MARKERS: &[&str] = &[
        "java", "jdk", "jre", "temurin", "adoptium", "corretto", "zulu", "liberica", "graal",
        "semeru",
    ];

    let mut bases = Vec::new();
    for key in ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"] {
        if let Some(path) = env::var_os(key) {
            bases.push(PathBuf::from(path));
        }
    }
    if let Some(local) = env::var_os("LOCALAPPDATA") {
        bases.push(PathBuf::from(local).join("Programs"));
    }
    if let Some(profile) = env::var_os("USERPROFILE") {
        bases.push(PathBuf::from(&profile).join(".jdks"));
    }
    if let Some(app_data) = env::var_os("APPDATA") {
        bases.push(PathBuf::from(app_data).join(".minecraft").join("runtime"));
    }

    let mut roots = Vec::new();
    for base in bases {
        let Ok(entries) = std::fs::read_dir(&base) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if MARKERS.iter().any(|marker| name.contains(marker)) {
                roots.push(entry.path());
            }
        }
    }
    deduplicate_paths(roots)
}

#[cfg(windows)]
fn expand_windows_environment(value: &str) -> String {
    let mut expanded = String::new();
    let mut remaining = value;
    while let Some(start) = remaining.find('%') {
        expanded.push_str(&remaining[..start]);
        let after_start = &remaining[start + 1..];
        let Some(end) = after_start.find('%') else {
            expanded.push_str(&remaining[start..]);
            return expanded;
        };
        let name = &after_start[..end];
        if name.is_empty() {
            expanded.push('%');
        } else if let Some(replacement) = env::var_os(name) {
            expanded.push_str(&replacement.to_string_lossy());
        } else {
            expanded.push('%');
            expanded.push_str(name);
            expanded.push('%');
        }
        remaining = &after_start[end + 1..];
    }
    expanded.push_str(remaining);
    expanded
}

fn deduplicate_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut unique = Vec::new();
    for path in paths {
        if !unique.iter().any(|existing| existing == &path) {
            unique.push(path);
        }
    }
    unique
}

fn java_executable() -> &'static str {
    if cfg!(windows) { "java.exe" } else { "java" }
}

fn parse_java_version(output: &str) -> Option<(String, u32)> {
    let version = output.lines().find_map(|line| {
        let marker = "version \"";
        let start = line.find(marker)? + marker.len();
        let end = line[start..].find('"')?;
        Some(line[start..start + end].to_string())
    })?;
    let numeric = version.split(['+', '-']).next()?;
    let mut parts = numeric
        .split('.')
        .filter(|part| !part.is_empty())
        .filter_map(|part| part.parse::<u32>().ok());
    let first = parts.next()?;
    let major = if first == 1 { parts.next()? } else { first };
    Some((version, major))
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    use super::parse_registry_java_homes;
    use super::{
        JavaRuntime, choose_java, default_java_major_for_minecraft, managed_java_search_roots,
        managed_runtime_home, managed_runtime_root, parse_java_version, resolve_java_major,
    };
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temporary_directory(label: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "mossbridge-java-layout-{label}-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn parses_modern_java_version() {
        let text = r#"openjdk version "21.0.13" 2026-01-20 LTS"#;
        assert_eq!(parse_java_version(text), Some(("21.0.13".to_string(), 21)));
    }

    #[test]
    fn parses_legacy_java_version() {
        let text = r#"java version "1.8.0_452""#;
        assert_eq!(parse_java_version(text), Some(("1.8.0_452".to_string(), 8)));
    }

    #[test]
    fn managed_runtime_layout_is_stable_and_never_double_nests_runtime() {
        let base = PathBuf::from("managed-java");
        assert_eq!(
            managed_runtime_home(&base, 17),
            base.join("runtime").join("temurin-17")
        );
        assert_eq!(
            managed_runtime_home(&base.join("runtime"), 21),
            base.join("runtime").join("temurin-21")
        );
        assert_eq!(
            managed_runtime_root(&base.join("runtime")),
            base.join("runtime")
        );
    }

    #[test]
    fn managed_search_roots_include_direct_legacy_runtimes_only() {
        let root = temporary_directory("search-roots");
        fs::create_dir_all(root.join("runtime")).unwrap();
        fs::create_dir_all(root.join("temurin-17")).unwrap();
        fs::create_dir_all(root.join("temurin-21")).unwrap();
        fs::create_dir_all(root.join("unrelated")).unwrap();
        fs::write(root.join("temurin-8"), b"not a directory").unwrap();

        let roots = managed_java_search_roots(&root);
        assert_eq!(
            roots,
            vec![
                root.join("runtime"),
                root.join("temurin-17"),
                root.join("temurin-21")
            ]
        );
        assert!(!roots.contains(&root.join("unrelated")));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn java_selection_requires_an_exact_requested_major() {
        let candidates = vec![
            PathBuf::from("java-17"),
            PathBuf::from("java-21"),
            PathBuf::from("java-8"),
        ];
        let inspect = |path: &std::path::Path| {
            let major = match path.to_string_lossy().as_ref() {
                "java-8" => 8,
                "java-17" => 17,
                "java-21" => 21,
                _ => 0,
            };
            Ok(JavaRuntime {
                path: path.to_path_buf(),
                version: format!("{major}.0"),
                major,
            })
        };

        assert_eq!(
            choose_java(candidates.clone(), Some(17), inspect)
                .unwrap()
                .major,
            17
        );
        assert_eq!(
            choose_java(candidates.clone(), Some(21), inspect)
                .unwrap()
                .major,
            21
        );
        assert_eq!(
            choose_java(candidates.clone(), Some(8), inspect)
                .unwrap()
                .major,
            8
        );
        assert!(choose_java(candidates, Some(22), inspect).is_none());
        let paths = vec![PathBuf::from("java-21"), PathBuf::from("java-17")];
        assert_eq!(
            choose_java(paths.clone(), Some(21), |path| {
                assert_eq!(
                    path,
                    std::path::Path::new("java-21"),
                    "unexpected extra probe"
                );
                inspect(path)
            })
            .unwrap()
            .major,
            21
        );
        assert_eq!(choose_java(paths, None, inspect).unwrap().major, 21);
    }

    #[test]
    fn legacy_java_policy_is_central_and_conservative() {
        assert_eq!(default_java_major_for_minecraft("1.6.4"), Some(8));
        assert_eq!(default_java_major_for_minecraft("1.16.5"), Some(8));
        assert_eq!(default_java_major_for_minecraft("1.17.1"), Some(16));
        assert_eq!(default_java_major_for_minecraft("1.18"), Some(17));
        assert_eq!(default_java_major_for_minecraft("1.20.4"), Some(17));
        assert_eq!(default_java_major_for_minecraft("1.20.5"), Some(21));
        assert_eq!(default_java_major_for_minecraft("1.21.1"), Some(21));
        assert_eq!(default_java_major_for_minecraft("24w14a"), None);
        assert_eq!(resolve_java_major("1.21.1", Some(17)), Some(17));
        assert_eq!(resolve_java_major("1.21.1", None), Some(21));
    }

    #[cfg(windows)]
    #[test]
    fn recursive_registry_queries_only_target_java_keys() {
        for key in super::JAVA_REGISTRY_KEYS {
            assert!(
                matches!(
                    key.rsplit('\\').next(),
                    Some("JavaSoft" | "Eclipse Adoptium" | "JDK")
                ),
                "{key}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn parses_registry_homes_with_existing_java_executable() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let home = std::env::temp_dir().join(format!(
            "mossbridge-java-registry-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(home.join("bin")).unwrap();
        fs::write(home.join("bin").join("java.exe"), b"test").unwrap();
        let output = format!(
            "    JavaHome    REG_EXPAND_SZ    {}\n",
            home.to_string_lossy()
        );

        let homes = parse_registry_java_homes(&output);
        assert_eq!(homes, vec![home.clone()]);
        assert!(parse_registry_java_homes(&output.replace("JavaHome", "Unrelated")).is_empty());
        fs::remove_dir_all(home).unwrap();
    }
}
