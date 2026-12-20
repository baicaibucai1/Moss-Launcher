use std::{
    fs::{self, File, Metadata},
    io::{Read, Seek, SeekFrom},
    path::{Component, Path, PathBuf},
    time::UNIX_EPOCH,
};

const MAX_READ_BYTES: u64 = 512 * 1024;
const MAX_TOTAL_READ_BYTES: u64 = MAX_READ_BYTES * 24;
const MAX_CRASH_REPORTS: usize = 8;
const MAX_HISTORY_REPORTS: usize = 24;
const MAX_DIRECTORY_ENTRIES: usize = 4096;
const MAX_EVIDENCE_ITEMS: usize = 4;
const MAX_EVIDENCE_CHARS: usize = 320;

#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CrashReport {
    pub title: String,
    pub cause: String,
    pub exception: Option<String>,
    pub advice: String,
    pub evidence: Vec<String>,
    pub source: String,
}

#[derive(Clone)]
struct Candidate {
    relative: PathBuf,
    source: String,
    modified_ms: u64,
    kind_order: u8,
    tail: bool,
}

pub(crate) fn analyze(
    game_root: &std::path::Path,
    started_at: u64,
    pid: u32,
    code: Option<i32>,
) -> Option<CrashReport> {
    let root = fs::canonicalize(game_root).ok()?;
    let mut candidates = crash_report_candidates(&root, Some(started_at));

    let hs_err_name = format!("hs_err_pid{pid}.log");
    if let Some(candidate) = fixed_candidate(&root, &hs_err_name, Some(started_at), 1, false) {
        candidates.push(candidate);
    }
    if code.is_some_and(|code| code != 0)
        && let Some(candidate) =
            fixed_candidate(&root, "logs/latest.log", Some(started_at), 2, true)
    {
        candidates.push(candidate);
    }

    let mut budget = MAX_TOTAL_READ_BYTES;
    let mut best: Option<(u8, u64, u8, CrashReport)> = None;
    for candidate in candidates {
        let Some(text) = read_candidate(
            &root,
            &candidate,
            candidate.tail,
            Some(started_at),
            &mut budget,
        ) else {
            continue;
        };
        let Some((rank, report)) = classify(&text, &candidate.source) else {
            continue;
        };
        let replace = best
            .as_ref()
            .is_none_or(|(best_rank, best_time, best_kind, _)| {
                (
                    rank,
                    candidate.modified_ms,
                    std::cmp::Reverse(candidate.kind_order),
                ) > (*best_rank, *best_time, std::cmp::Reverse(*best_kind))
            });
        if replace {
            best = Some((rank, candidate.modified_ms, candidate.kind_order, report));
        }
    }
    best.map(|(_, _, _, report)| report)
}

pub(crate) fn latest(game_root: &std::path::Path) -> Option<CrashReport> {
    let root = fs::canonicalize(game_root).ok()?;
    let mut candidates = crash_report_candidates(&root, None);
    candidates.extend(hs_err_candidates(&root, None));
    candidates.sort_by(|left, right| {
        right
            .modified_ms
            .cmp(&left.modified_ms)
            .then_with(|| left.source.cmp(&right.source))
    });
    candidates.truncate(MAX_HISTORY_REPORTS);

    let mut budget = MAX_TOTAL_READ_BYTES;
    for candidate in candidates {
        let Some(text) = read_candidate(&root, &candidate, false, None, &mut budget) else {
            continue;
        };
        if let Some((_, report)) = classify(&text, &candidate.source) {
            return Some(report);
        }
    }
    None
}

fn crash_report_candidates(root: &Path, min_modified: Option<u64>) -> Vec<Candidate> {
    let directory_relative = Path::new("crash-reports");
    let Some((directory, metadata)) = checked_relative(root, directory_relative) else {
        return Vec::new();
    };
    if !metadata.is_dir() {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };

    let mut candidates = Vec::new();
    for entry in entries.flatten().take(MAX_DIRECTORY_ENTRIES) {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with("crash-")
            || !name.to_string_lossy().ends_with(".txt")
        {
            continue;
        }
        let relative = directory_relative.join(&name);
        let Some((_, metadata)) = checked_relative(root, &relative) else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let Some(modified_ms) = modified_ms(&metadata) else {
            continue;
        };
        if min_modified.is_some_and(|minimum| modified_ms < minimum) {
            continue;
        }
        let name = name.to_string_lossy();
        candidates.push(Candidate {
            source: format!("crash-reports/{}", sanitize_source_name(&name)),
            relative,
            modified_ms,
            kind_order: 0,
            tail: false,
        });
    }
    candidates.sort_by(|left, right| {
        right
            .modified_ms
            .cmp(&left.modified_ms)
            .then_with(|| left.source.cmp(&right.source))
    });
    candidates.truncate(MAX_CRASH_REPORTS);
    candidates
}

fn hs_err_candidates(root: &Path, min_modified: Option<u64>) -> Vec<Candidate> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut candidates = Vec::new();
    for entry in entries.flatten().take(MAX_DIRECTORY_ENTRIES) {
        let name = entry.file_name();
        let name_text = name.to_string_lossy();
        if !is_hs_err_name(&name_text) {
            continue;
        }
        let relative = PathBuf::from(&name);
        let Some((_, metadata)) = checked_relative(root, &relative) else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let Some(modified_ms) = modified_ms(&metadata) else {
            continue;
        };
        if min_modified.is_some_and(|minimum| modified_ms < minimum) {
            continue;
        }
        candidates.push(Candidate {
            relative,
            source: name_text.into_owned(),
            modified_ms,
            kind_order: 1,
            tail: false,
        });
    }
    candidates
}

fn fixed_candidate(
    root: &Path,
    relative: &str,
    min_modified: Option<u64>,
    kind_order: u8,
    tail: bool,
) -> Option<Candidate> {
    let relative = if relative == "logs/latest.log" {
        PathBuf::from("logs").join("latest.log")
    } else {
        PathBuf::from(relative)
    };
    let (_, metadata) = checked_relative(root, &relative)?;
    if !metadata.is_file() {
        return None;
    }
    let modified_ms = modified_ms(&metadata)?;
    if min_modified.is_some_and(|minimum| modified_ms < minimum) {
        return None;
    }
    Some(Candidate {
        source: if relative == Path::new("logs").join("latest.log") {
            "logs/latest.log".to_string()
        } else {
            sanitize_source_name(&relative.file_name()?.to_string_lossy())
        },
        relative,
        modified_ms,
        kind_order,
        tail,
    })
}

fn is_hs_err_name(name: &str) -> bool {
    name.strip_prefix("hs_err_pid")
        .and_then(|value| value.strip_suffix(".log"))
        .is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|byte| byte.is_ascii_digit()))
}

fn modified_ms(metadata: &Metadata) -> Option<u64> {
    let elapsed = metadata.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    u64::try_from(elapsed.as_millis()).ok()
}

fn checked_relative(root: &Path, relative: &Path) -> Option<(PathBuf, Metadata)> {
    if relative.as_os_str().is_empty() || relative.is_absolute() {
        return None;
    }
    let components: Vec<_> = relative.components().collect();
    if components.is_empty() {
        return None;
    }
    let mut path = root.to_path_buf();
    for (index, component) in components.iter().enumerate() {
        let Component::Normal(part) = component else {
            return None;
        };
        path.push(part);
        let metadata = fs::symlink_metadata(&path).ok()?;
        if is_link_or_reparse(&metadata) {
            return None;
        }
        let is_last = index + 1 == components.len();
        if (is_last && !metadata.is_file() && !metadata.is_dir())
            || (!is_last && !metadata.is_dir())
        {
            return None;
        }
    }

    let canonical = fs::canonicalize(&path).ok()?;
    if !canonical.starts_with(root) {
        return None;
    }
    let metadata = fs::metadata(&canonical).ok()?;
    if !metadata.is_file() && !metadata.is_dir() {
        return None;
    }
    Some((canonical, metadata))
}

use launcher_core::paths::is_link_or_reparse;

fn read_candidate(
    root: &Path,
    candidate: &Candidate,
    tail: bool,
    min_modified: Option<u64>,
    budget: &mut u64,
) -> Option<String> {
    let (path, metadata) = checked_relative(root, &candidate.relative)?;
    if !metadata.is_file() {
        return None;
    }
    let mut file = File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    if min_modified
        .is_some_and(|minimum| modified_ms(&metadata).is_none_or(|modified| modified < minimum))
    {
        return None;
    }

    let limit = MAX_READ_BYTES.min(*budget);
    if limit == 0 {
        return None;
    }
    let to_read = metadata.len().min(limit);
    if to_read == 0 {
        return None;
    }
    if tail && metadata.len() > limit {
        file.seek(SeekFrom::End(-(limit as i64))).ok()?;
    }
    let mut bytes = Vec::with_capacity(to_read as usize);
    file.take(to_read).read_to_end(&mut bytes).ok()?;
    if bytes.is_empty() {
        return None;
    }
    *budget = budget.saturating_sub(bytes.len() as u64);
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn classify(text: &str, source: &str) -> Option<(u8, CrashReport)> {
    let filtered = text
        .lines()
        .filter(|line| !is_chat_line(line))
        .collect::<Vec<_>>()
        .join("\n");
    let text = filtered.as_str();
    let lower = text.to_ascii_lowercase();

    if let Some(report) = startup_failure(text, &lower, source) {
        return Some(report);
    }

    let fabric_missing = lower.contains("incompatible mods found!")
        || lower.contains("mod resolution encountered an incompatible mod set")
        || ((lower.contains("requires") || lower.contains("depends on"))
            && lower.contains("which is missing"));
    let forge_missing = lower.contains("missing or unsupported mandatory dependencies")
        || lower.contains("missingmodsexception")
        || (lower.contains("modloadingexception")
            && lower.contains("requires")
            && lower.contains("currently,")
            && lower.contains("is not installed"));
    if fabric_missing || forge_missing {
        return Some(build(
            Failure::Dependency,
            "缺少模组前置或依赖版本不匹配",
            "模组加载器检测到缺少前置模组，或现有依赖版本不满足模组要求。",
            "补齐日志列出的前置模组并选择兼容版本，然后重新启动游戏。",
            text,
            &[
                "incompatible mods found",
                "mod resolution",
                "missing or unsupported mandatory dependencies",
                "missingmodsexception",
                "which is missing",
                "depends on",
                "requires",
                "is not installed",
            ],
            source,
        ));
    }

    if lower.contains("unsupportedclassversionerror")
        || (lower.contains("has been compiled by a more recent version of the java runtime")
            && lower.contains("class file"))
        || (lower.contains("class file version") && lower.contains("this is only up to"))
    {
        return Some(build(
            Failure::Java,
            "Java 版本不兼容",
            "当前 Java 版本过旧，或与游戏、加载器或模组要求的类文件版本不匹配。",
            "请为该实例选择符合 Minecraft 和加载器要求的 Java 版本（常见为 Java 17 或 21）。",
            text,
            &[
                "unsupportedclassversionerror",
                "more recent version of the java runtime",
                "class file version",
                "this is only up to",
            ],
            source,
        ));
    }

    let oom_exception = lower.contains("java.lang.outofmemoryerror:")
        || (lower.contains("outofmemoryerror")
            && (lower.contains("heap space")
                || lower.contains("metaspace")
                || lower.contains("direct buffer")
                || lower.contains("gc overhead")
                || lower.contains("native thread")));
    let oom_native = lower
        .contains("there is insufficient memory for the java runtime environment to continue")
        || (lower.contains("native memory allocation") && lower.contains("failed"));
    if oom_exception || oom_native {
        let cause = if lower.contains("java heap space") || lower.contains("gc overhead") {
            "Java 堆内存耗尽（OutOfMemoryError: Java heap space）。"
        } else if oom_native
            || lower.contains("native thread")
            || lower.contains("direct buffer")
            || lower.contains("metaspace")
        {
            "JVM 无法分配足够的本地内存或线程资源。"
        } else {
            "Java 进程发生内存耗尽错误（OutOfMemoryError）。"
        };
        return Some(build(
            Failure::Memory,
            "游戏内存不足",
            cause,
            "减少模组、视距或其他内存占用，并在系统可用内存范围内调整实例分配的内存。",
            text,
            &[
                "outofmemoryerror",
                "insufficient memory",
                "native memory allocation",
                "unable to create native thread",
                "heap space",
                "metaspace",
                "direct buffer",
            ],
            source,
        ));
    }

    let glfw_fatal = lower.contains("glfw error 65542")
        || lower.contains("glfw error 65543")
        || lower.contains("pixel format not accelerated")
        || lower.contains("failed to create glfw window")
        || lower.contains("failed to create opengl context")
        || lower.contains("driver does not appear to support opengl")
        || lower.contains("couldn't create window")
        || (lower.contains("glfw error")
            && (lower.contains("wgl: failed to create")
                || lower.contains("glx: failed to create")
                || lower.contains("egl: failed to create")));
    let vulkan_fatal = lower.contains("vk_error_initialization_failed")
        || lower.contains("vk_error_incompatible_driver")
        || lower.contains("vk_error_out_of_device_memory")
        || lower.contains("vk_error_device_lost");
    let gpu_native = (lower.contains("exception_access_violation")
        || lower.contains("problematic frame:"))
        && has_gpu_module(&lower);
    if glfw_fatal || vulkan_fatal || gpu_native {
        return Some(build(
            Failure::Graphics,
            "显卡驱动或图形接口故障",
            "显卡驱动或 OpenGL/Vulkan 初始化、渲染过程失败。",
            "更新或重装显卡驱动，确认显卡支持所需的 OpenGL/Vulkan 版本；双显卡设备请选择高性能显卡。",
            text,
            &[
                "glfw error",
                "pixel format not accelerated",
                "failed to create glfw window",
                "opengl context",
                "does not appear to support opengl",
                "couldn't create window",
                "vk_error_",
                "exception_access_violation",
                "problematic frame:",
            ],
            source,
        ));
    }

    let mixin_failure = lower.contains("mixinapplyerror")
        || lower.contains("mixinapplyexception")
        || lower.contains("mixintransformererror")
        || lower.contains("mixinpreprocessorexception")
        || lower.contains("mixin apply failed")
        || lower.contains("mixin injection failed")
        || (lower.contains("mixin") && lower.contains("failed to inject"));
    if mixin_failure {
        return Some(build(
            Failure::Mixin,
            "模组注入失败",
            if lower.contains("classnotfoundexception") || lower.contains("noclassdeffounderror") {
                "模组在应用 Mixin 补丁时找不到所需的类，可能缺少依赖或存在版本冲突。"
            } else {
                "Mixin 补丁未能应用，可能是模组与游戏或其他模组版本不兼容。"
            },
            "检查证据中点名的模组，更新或移除不兼容版本后重试。",
            text,
            &[
                "mixinapplyerror",
                "mixinapplyexception",
                "mixintransformererror",
                "mixinpreprocessorexception",
                "caused by:",
                "from mod ",
                "failed to inject",
            ],
            source,
        ));
    }

    let fatal_context = lower.contains("could not execute entrypoint")
        || lower.contains("failure message:")
        || lower.contains("---- minecraft crash report ----")
        || lower.contains("encountered an unexpected exception")
        || lower.contains("unreported exception thrown")
        || lower.contains("a fatal error has been detected by the java runtime environment")
        || lower.contains("exception in thread \"main\"");
    let linkage_error = lower.contains("java.lang.nosuchmethoderror")
        || lower.contains("java.lang.nosuchfielderror")
        || lower.contains("java.lang.noclassdeffounderror")
        || lower.contains("java.lang.classnotfoundexception");
    if linkage_error && fatal_context {
        return Some(build(
            Failure::Linkage,
            "模组或运行库版本不兼容",
            "游戏或模组在运行时找不到所需的类或方法，通常由模组、加载器或安装文件版本不匹配引起。",
            "更新加载器并检查最近安装或更新的模组，移除不匹配的版本后重试。",
            text,
            &[
                "nosuchmethoderror",
                "nosuchfielderror",
                "noclassdeffounderror",
                "classnotfoundexception",
                "caused by:",
            ],
            source,
        ));
    }

    if fatal_context {
        return Some(build(
            Failure::General,
            "游戏运行崩溃",
            "日志包含 Minecraft 或 JVM 的致命异常或崩溃报告，但未命中已识别的具体原因。",
            "查看证据中的首个异常，并检查最近安装或更新的模组与加载器版本。",
            text,
            &[
                "caused by:",
                "exception",
                "error",
                "sigsegv",
                "exception_access_violation",
                "problematic frame",
                "fatal error",
            ],
            source,
        ));
    }

    None
}

fn startup_failure(text: &str, lower: &str, source: &str) -> Option<(u8, CrashReport)> {
    // Match the failure line itself. A warning elsewhere in latest.log can be unrelated.
    let rules: &[(&[&str], &str, &str, &str)] = &[
        (
            &[
                "unrecognized vm option",
                "improperly specified vm option",
                "unrecognized option: -x",
            ],
            "Java 启动参数无效",
            "当前 Java 无法识别或解析启动参数。",
            "在实例设置中检查 Java 版本和自定义 JVM 参数，先移除不兼容的参数再启动。",
        ),
        (
            &[
                "duplicatemodsexception",
                "found duplicate mods:",
                "duplicate mods found",
            ],
            "存在重复模组",
            "加载器发现多个文件提供同一个模组。",
            "打开 Mod 列表检查冲突，只保留与当前游戏和加载器兼容的一份。",
        ),
        (
            &[
                "sessionlockexception",
                "directorylock$lockexception",
                "overlappingfilelockexception",
                "being used by another process",
                "另一个程序正在使用此文件",
            ],
            "世界或文件被占用",
            "游戏未能取得文件的独占访问权。",
            "确认其他游戏或同步程序已完成写入并正常退出，再重新打开世界。请勿手动删除存档锁。",
        ),
        (
            &[
                "java.net.bindexception: address already in use",
                "java.net.bindexception: 地址已在使用",
            ],
            "本机端口被占用",
            "游戏或模组无法监听指定的本地端口。",
            "检查是否有重复运行的实例，或在开放局域网和模组设置中改用其他可用端口。",
        ),
        (
            &[
                "no space left on device",
                "not enough space on the disk",
                "磁盘空间不足",
                "磁盘没有足够的空间",
            ],
            "磁盘空间不足",
            "游戏无法继续写入文件。",
            "检查系统盘和实例所在磁盘的剩余空间，腾出空间后重试。保留存档及其备份。",
        ),
        (
            &[
                "java.nio.file.accessdeniedexception",
                "permission denied",
                "access is denied",
                "拒绝访问",
            ],
            "无法访问游戏文件",
            "游戏读取或写入文件时被系统拒绝。",
            "检查当前账户对实例和共享文件目录的读写权限，同时检查文件是否只读或被占用。",
        ),
    ];
    for line in lower.lines().rev() {
        if line.contains("/warn]")
            || line.contains("/info]")
            || line.trim_start().starts_with("at ")
        {
            continue;
        }
        if let Some(&(needles, title, cause, advice)) = rules
            .iter()
            .find(|(needles, ..)| needles.iter().any(|needle| line.contains(needle)))
        {
            return Some(build(
                Failure::Startup,
                title,
                cause,
                advice,
                text,
                needles,
                source,
            ));
        }
    }
    None
}

fn has_gpu_module(lower: &str) -> bool {
    const MODULES: &[&str] = &[
        "nvoglv",
        "nvglv",
        "nvwgf2um",
        "atiogl",
        "atio6axx",
        "atidxx",
        "amdvlk",
        "ig7icd",
        "ig9icd",
        "igd10",
        "igd12",
        "igdusc",
        "igxelpic",
        "opengl32.dll",
        "libnvidia-glcore",
        "libglx_nvidia",
        "libvulkan",
        "vulkan-1.dll",
    ];
    MODULES.iter().any(|module| lower.contains(module))
}

enum Failure {
    General = 40,
    Linkage = 66,
    Mixin = 72,
    Graphics = 84,
    Dependency = 85,
    Memory = 88,
    Java = 90,
    Startup = 91,
}

fn build(
    kind: Failure,
    title: &str,
    cause: &str,
    advice: &str,
    text: &str,
    needles: &[&str],
    source: &str,
) -> (u8, CrashReport) {
    let mut evidence = collect_evidence(text, needles);
    if evidence.is_empty() {
        evidence = collect_evidence(
            text,
            &[
                "exception",
                "error",
                "fatal",
                "sigsegv",
                "exception_access_violation",
                "problematic frame",
            ],
        );
    }
    let mut report = CrashReport {
        exception: None,
        title: title.to_string(),
        cause: cause.to_string(),
        advice: advice.to_string(),
        evidence,
        source: source.to_string(),
    };
    explain_failure(&mut report, text, &kind);
    (kind as u8, report)
}

fn mod_label(text: &str, id: &str) -> String {
    // Only look up names for IDs explicitly identified in the failure.
    for line in text.lines().filter(|line| line.contains(id)) {
        let mut cols = line.split('|').skip(1).map(str::trim);
        if let (Some(name), Some(key), Some(version)) = (cols.next(), cols.next(), cols.next())
            && key == id
            && !name.is_empty()
            && !version.is_empty()
            && let Some(label) = redact_line(&format!("{name} {version}"))
        {
            return truncate_chars(&label, 75);
        }
        if let Some(value) = line
            .trim()
            .strip_prefix(id)
            .and_then(|s| s.strip_prefix(": "))
            && value
                .split_whitespace()
                .last()
                .is_some_and(|v| v.starts_with(|c: char| c.is_ascii_digit()))
            && let Some(label) = redact_line(value)
        {
            return truncate_chars(&label, 75);
        }
    }
    id.to_owned()
}

fn mod_id(value: &str) -> Option<&str> {
    let id = value
        .trim_start_matches(['\'', '"'])
        .split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-'))
        .next()?;
    (!id.is_empty() && id.len() <= 64).then_some(id)
}

fn missing_symbol(line: &str) -> Option<String> {
    for (marker, kind) in [
        ("ClassNotFoundException:", "类"),
        ("NoClassDefFoundError:", "类"),
        ("NoSuchMethodError:", "方法"),
        ("NoSuchFieldError:", "字段"),
    ] {
        if let Some((_, tail)) = line.split_once(marker) {
            let raw = tail.trim().trim_matches('\'');
            if raw.starts_with("Could not initialize class") {
                return None;
            }
            let token = raw.split('(').next()?.split_whitespace().next_back()?;
            if token
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._$/".contains(c))
            {
                let name = token.rsplit(['.', '/']).next()?;
                return Some(format!("找不到{kind}「{}」", truncate_chars(name, 90)));
            }
        }
    }
    None
}

fn explain_failure(report: &mut CrashReport, text: &str, kind: &Failure) {
    let lines = || {
        text.lines()
            .map(str::trim)
            .filter(|l| !l.starts_with("at "))
    };
    let cause = lines()
        .rev()
        .filter(|l| l.starts_with("Caused by:"))
        .find_map(redact_line)
        .or_else(|| {
            lines()
                .find(|l| l.starts_with("java.") || l.starts_with("Failure message:"))
                .and_then(redact_line)
        });
    if let Some(line) = &cause {
        report.exception = Some(truncate_chars(line.trim_start_matches("Caused by: "), 220));
    }
    if matches!(kind, Failure::Startup) {
        return;
    }
    let missing = cause.as_deref().and_then(missing_symbol);
    let lower = text.to_ascii_lowercase();
    if matches!(kind, Failure::Java) {
        if let Some(line) = lines().find(|l| {
            l.contains("UnsupportedClassVersionError") && l.contains("class file version")
        }) {
            let versions = line.replace("class file versions up to ", "class file version ");
            let mut versions = versions
                .split("class file version ")
                .skip(1)
                .filter_map(|s| s.split('.').next()?.parse::<u16>().ok()?.checked_sub(44));
            if let (Some(required), Some(current)) = (versions.next(), versions.next())
                && required > current
                && current >= 8
            {
                report.cause =
                    format!("当前运行环境为 Java {current}，报错的类至少需要 Java {required}。");
                report.advice =
                    format!("在实例设置中选择符合游戏和加载器要求的 Java {required} 或更高版本。");
            }
        }
        return;
    }
    if matches!(kind, Failure::Memory) {
        if lower.contains("outofmemoryerror: metaspace") {
            report.cause = "Java 用于加载类的元空间已耗尽。".into();
            report.advice = "检查 JVM 参数是否限制了 MaxMetaspaceSize，并核对系统可用内存。".into();
        }
        return;
    }
    if matches!(kind, Failure::Graphics) {
        if lower.contains("glfw error 65542") {
            report.cause =
                "创建游戏窗口时，当前显卡驱动未提供可用的 OpenGL 接口（GLFW 65542）。".into();
        }
        return;
    }
    if let Some(line) = lines()
        .find(|l| {
            (l.contains(" requires ") || l.contains(" depends on "))
                && (l.contains("which is missing")
                    || l.contains("but only")
                    || l.starts_with("Failure message:"))
        })
        .and_then(redact_line)
    {
        let line = line
            .trim_start_matches("Failure message: ")
            .trim_start_matches("- ");
        if let Some((owner, req)) = line
            .split_once(" requires ")
            .or_else(|| line.split_once(" depends on "))
        {
            let req = req
                .split(", which")
                .next()
                .unwrap_or(req)
                .split(", but")
                .next()
                .unwrap_or(req);
            let problem = if line.contains("which is missing") {
                "未找到该依赖"
            } else {
                "当前环境未满足此要求"
            };
            report.cause = format!(
                "{} 需要 {}，{problem}。",
                truncate_chars(owner, 70),
                truncate_chars(req, 120)
            );
            return;
        }
    }
    if matches!(kind, Failure::Mixin)
        && let Some(line) = lines()
            .rev()
            .find(|l| {
                l.contains("from mod ")
                    && l.to_ascii_lowercase().contains("mixin")
                    && (l.contains("Exception")
                        || l.contains("Error")
                        || l.to_ascii_lowercase().contains("failed"))
            })
            .and_then(redact_line)
        && let Some((patch, owner)) = line.split_once("from mod ")
        && let Some(id) = mod_id(owner)
    {
        let owner = mod_label(text, id);
        let target = patch
            .split_once(".compat.")
            .and_then(|(_, v)| mod_id(v))
            .filter(|v| *v != id)
            .map(|id| mod_label(text, id));
        let action = target
            .as_ref()
            .map(|name| format!("为 {name} 应用 Mixin 兼容补丁"))
            .unwrap_or_else(|| "应用 Mixin 补丁".into());
        report.title = format!("{owner} 的模组注入失败");
        report.cause = format!(
            "在{action}时，{}。可能是依赖缺失或版本不匹配。",
            missing.as_deref().unwrap_or("补丁未能应用到目标代码")
        );
        report.advice = if let Some(target) = target {
            format!("先核对 {owner} 与 {target} 是否支持搭配使用，再核对游戏版本和加载器。")
        } else {
            format!("检查 {owner} 的前置依赖，以及它支持的游戏和加载器版本。")
        };
        if !report.evidence.iter().any(|e| e.contains("from mod ")) {
            report
                .evidence
                .insert(0, truncate_chars(&line, MAX_EVIDENCE_CHARS));
            report.evidence.truncate(MAX_EVIDENCE_ITEMS);
        }
        return;
    }
    if let Some(line) = lines()
        .rev()
        .find(|l| l.contains("Could not execute entrypoint") && l.contains("provided by "))
        .and_then(redact_line)
        && let Some(id) = line.split_once("provided by ").and_then(|(_, v)| mod_id(v))
    {
        report.title = format!("{} 初始化失败", mod_label(text, id));
        report.cause = format!(
            "加载器执行该模组的入口时，{}。",
            missing.as_deref().unwrap_or("模组抛出了异常")
        );
    } else if let Some(reason) = missing {
        report.cause = format!("游戏运行时{reason}。可能缺少依赖，或模组与运行库的版本不匹配。");
    }
}

fn collect_evidence(text: &str, needles: &[&str]) -> Vec<String> {
    let mut evidence = Vec::new();
    // Prefer the deepest Java cause over incidental mixin names on stack frames.
    let causes = text
        .lines()
        .rev()
        .filter(|l| l.trim_start().starts_with("Caused by:"));
    for line in causes.chain(text.lines()) {
        if line.trim_start().starts_with("at ") {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if !needles.iter().any(|needle| lower.contains(needle)) {
            continue;
        }
        let Some(line) = redact_line(line) else {
            continue;
        };
        let line = truncate_chars(&line, MAX_EVIDENCE_CHARS);
        if evidence.contains(&line) {
            continue;
        }
        evidence.push(line);
        if evidence.len() == MAX_EVIDENCE_ITEMS {
            break;
        }
    }
    evidence
}

fn redact_line(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() || is_chat_line(&collapsed) {
        return None;
    }
    // Omit entire sensitive lines rather than attempting to parse credentials.
    let lower = collapsed.to_ascii_lowercase();
    if [
        "token",
        "password",
        "secret",
        "session",
        "authorization",
        "bearer",
        "cookie",
        "api-key",
        "api_key",
        "access_key",
        "private_key",
        "apikey",
        "uuid",
        "username",
        "xuid",
        "http://",
        "https://",
        ":\\",
        ":/",
        "/users/",
        "/home/",
        "--user",
        "--server",
        "--client",
    ]
    .iter()
    .any(|key| lower.contains(key))
    {
        return None;
    }
    Some(collapsed)
}

fn is_chat_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("[chat]")
        || lower.contains("[not secure]")
        || lower.contains(" whispers to you:")
        || lower.contains(" whispers: ")
        || lower.contains("]: <")
        || lower.contains("]: [not secure] <")
}

fn sanitize_source_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|character| {
            if character.is_control() || matches!(character, '/' | '\\') {
                '_'
            } else {
                character
            }
        })
        .collect();
    let redacted = redact_line(&cleaned).unwrap_or_else(|| "<隐藏>".to_string());
    truncate_chars(&redacted, 120)
}

fn truncate_chars(value: &str, limit: usize) -> String {
    if value.chars().count() <= limit {
        return value.to_string();
    }
    let mut truncated: String = value.chars().take(limit.saturating_sub(1)).collect();
    truncated.push('…');
    truncated
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diagnose(text: &str) -> CrashReport {
        classify(text, "sample").unwrap().1
    }

    #[test]
    fn identifies_startup_errors_without_exposing_private_paths() {
        for (line, title) in [
            ("Unrecognized VM option 'TestFlag'", "Java 启动参数无效"),
            (
                "net.minecraftforge.fml.loading.moddiscovery.DuplicateModsException",
                "存在重复模组",
            ),
            (
                "Caused by: java.net.BindException: Address already in use: bind",
                "本机端口被占用",
            ),
            (
                "java.io.IOException: No space left on device",
                "磁盘空间不足",
            ),
            (
                "java.nio.file.AccessDeniedException: C:\\private\\options.txt",
                "无法访问游戏文件",
            ),
            (
                "DirectoryLock$LockException: C:\\private\\session.lock",
                "世界或文件被占用",
            ),
        ] {
            let report = diagnose(line);
            assert_eq!(report.title, title);
            assert!(!serde_json::to_string(&report).unwrap().contains("private"));
            assert!(!report.advice.is_empty());
        }
    }

    #[test]
    fn ignores_unrelated_warnings_and_sensitive_evidence() {
        let text =
            "[main/WARN]: Permission denied\n[Render thread/INFO]: Found duplicate mods: example";
        assert!(classify(text, "sample").is_none());
        let report = diagnose("Caused by: java.io.IOException: Permission denied api_key=private");
        assert!(report.exception.is_none() && report.evidence.is_empty());
    }

    #[test]
    fn names_patch_and_target_from_failure_not_stack() {
        let report = diagnose(
            "MixinTransformerError\nat TRANSFORMER/other@1.0/a.Mixin from mod other\nCaused by: MixinPreProcessorException: mixins.foo.compat.bar.json:Render from mod foo\nCaused by: java.lang.ClassNotFoundException: a.b.Render$Options\nfoo.jar |Foo Mod |foo |2.0 |manifest\nbar.jar |Bar |bar |1.1 |manifest",
        );
        assert!(report.title.contains("Foo Mod 2.0"));
        assert!(report.cause.contains("Bar 1.1") && report.cause.contains("Render$Options"));
        assert!(!report.title.contains("other"));
    }

    #[test]
    fn ignores_incidental_mod_names_and_private_lines() {
        let report = diagnose(
            "---- Minecraft Crash Report ----\n[CHAT] MixinApplyError from mod chatmod\nat TRANSFORMER/other@4/game.Render\nCaused by: java.lang.IllegalArgumentException: password=private\nother.jar |Other |other |4 |manifest",
        );
        assert!(report.exception.is_none());
        assert!(!report.title.contains("Other"));
        assert!(!format!("{report:?}").contains("private"));
        let report = diagnose(
            "MixinApplyError from mod something\njava.lang.OutOfMemoryError: Java heap space",
        );
        assert!(report.cause.contains("堆内存"));
    }

    #[test]
    fn explains_entrypoint_dependency_and_runtime_errors() {
        let report = diagnose(
            "Could not execute entrypoint stage 'main' due to errors, provided by 'example'!\nCaused by: java.lang.NoSuchMethodError: 'void example.Api.init()'\nexample: Example Mod 3.0",
        );
        assert!(report.title.contains("Example Mod 3.0") && report.cause.contains("init"));
        let report = diagnose(
            "- Mod 'Tools' (tools) 2.1 requires version 4 of mod 'Core' (core), which is missing!",
        );
        assert!(
            report.cause.contains("Tools")
                && report.cause.contains("Core")
                && report.cause.contains("未找到")
        );
        let report = diagnose(
            "java.lang.UnsupportedClassVersionError: Game (class file version 65.0), this version only recognizes class file versions up to 61.0",
        );
        assert!(report.cause.contains("Java 21") && report.cause.contains("Java 17"));
    }
    #[test]
    fn crash_analysis_is_per_launch_and_skips_chat_and_secrets() {
        let root = std::env::temp_dir().join(format!(
            "moss-crash-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("logs")).unwrap();
        fs::create_dir_all(root.join("crash-reports")).unwrap();
        fs::write(
            root.join("logs/latest.log"),
            "[CHAT] java.lang.OutOfMemoryError\n[WARN] ClassNotFoundException: Something",
        )
        .unwrap();
        assert!(analyze(&root, 0, 7, Some(1)).is_none());
        fs::write(
            root.join("logs/latest.log"),
            "java.lang.OutOfMemoryError: Java heap space",
        )
        .unwrap();
        assert!(analyze(&root, 0, 7, Some(0)).is_none());
        assert!(analyze(&root, 0, 7, None).is_none());
        assert!(analyze(&root, 0, 7, Some(1)).is_some());
        fs::write(root.join("crash-reports/crash-example-client.txt"),"---- Minecraft Crash Report ----\nMixinTransformerError: failed\nCaused by: MixinPreProcessorException from mod sample\nCaused by: java.lang.ClassNotFoundException: game.Renderer\nCaused by: --accessToken private").unwrap();
        assert!(analyze(&root, u64::MAX, 7, Some(1)).is_none());
        let result = latest(&root).unwrap();
        assert!(result.cause.contains("Mixin"));
        assert!(result.evidence.iter().any(|e| e.contains("game.Renderer")));
        assert!(!result.evidence.join("").contains("private"));
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    #[ignore = "requires a read-only sample instance"]
    fn sample_report() {
        let root = PathBuf::from(std::env::var_os("MOSS_CRASH_SAMPLE").unwrap());
        let report = latest(&root).unwrap();
        assert!(report.cause.contains("Mixin"));
        assert!(
            report
                .evidence
                .iter()
                .any(|e| e.contains("ClassNotFoundException")),
            "{:?}",
            report.evidence
        );
        println!("{} {} {}", report.title, report.cause, report.source);
    }
}
