# Moss 启动器架构：当前实现与演进计划

- 状态：当前实现说明 + 分阶段演进计划
- 最后更新：2026-12-13
- 适用平台：Windows 10/11 x64；服务端 CLI 可在 Linux 构建
- 技术栈：Rust 2024 workspace、Tauri 2、React 19、TypeScript、Vite、pnpm
- 变更规则：本文档区分“已实现”“部分实现”和“规划中”。规划内容不得被当作现有行为。

## 1. 产品定位

Moss 启动器是一个 Minecraft Java 版桌面启动器。常规启动器能力和服务器接入能力是并列的两个方向：

1. 常规启动器：Java 检测/安装、Minecraft 版本安装、加载器安装、实例、整合包导入/导出、账户、启动参数、服务器状态。
2. 服务器接入与 CLI：私服清单同步、服务器资源完整性校验、私服账户与设备证明、稳定 UUID、`tools/launcher-cli`、`tools/server-cli` 和共享协议。

服务器功能必须复用通用启动器的实例、下载、安装、完整性和任务基础设施，不能把桌面端收缩成“只能运行某个私服的发行器”，也不能让服务器专用逻辑污染通用启动路径。

[好友联机](friends-p2p.md) 由桌面端 `src-tauri/src/friends` 管理陶瓦和 Iroh。`routing.rs` 负责开房选路、双通道合并、访客探测和换线。退房使用整个会话的 `sessionId`，下载确认与启动使用当前线路的 `id`。线路变化后旧请求失效，原下载令牌取消。只有通过世界状态查询的本机回环地址可用于本次游戏启动。房间与私服账户、清单同步及服务端 CLI 相互独立。

## 2. 仓库结构与职责

```text
.
├─ src/                          React + TypeScript 前端
├─ src-tauri/                    Tauri 2 应用、命令、窗口、托盘和桌面集成
├─ crates/
│  ├─ launcher-core/             与 Tauri 解耦的客户端核心
│  ├─ server-core/               独立服务端领域逻辑，负责 V2 描述与准入判定
│  └─ mossbridge-protocol/       客户端、服务端和 Tauri 共享的数据结构与校验
├─ tools/
│  ├─ launcher-cli/              客户端调试/自动化 CLI
│  └─ server-cli/                服务端清单生成、校验、静态发布和账户服务
├─ server-bridge/                NeoForge 登录桥接（Gradle）
├─ docs/                         架构、同步协议、账户等文档
└─ .github/workflows/ci.yml      根目录 CI 与发布产物校验
```

职责边界：

- `launcher-core`：版本目录、Java、加载器目录与安装、整合包、本地模组、Modrinth、服务器同步、事务、任务、下载和启动参数生成。
- `mossbridge-protocol`：跨端稳定的清单、目录、账户和证明数据结构；位于服务端与客户端之间。
- Tauri：窗口、托盘、用户交互、桌面命令、事件转发和现有 `instances.json` 管理。
- `launcher-cli`：命令行参数、文本/JSON 输出、退出码和脚本集成；安装逻辑调用 `launcher-core`。
- `server-cli`：服务器侧构建、发布、账户和 HTTP 服务；不复制客户端安装逻辑。

## 3. 当前架构总览

```text
React 19 UI
  └─ src/api.ts（手写 TypeScript 契约）
       └─ Tauri invoke / listen
            └─ src-tauri/src/commands.rs、pack_portal.rs、instances.rs、server_accounts.rs
                 └─ launcher-core
                      ├─ task.rs       任务状态、取消令牌、错误分类
                      ├─ plan.rs       InstallPlan 与依赖执行器
                      ├─ download.rs   统一下载器
                      ├─ version_catalog.rs Mojang 版本清单、缓存与 Java 要求
                      ├─ loader_catalog.rs Fabric/Quilt/Forge/NeoForge 版本目录
                      ├─ mods.rs       本地 mods 元数据扫描与启用/禁用
                      ├─ modrinth.rs   Modrinth 搜索、依赖计划与事务安装
                      ├─ transaction.rs 文件事务与恢复
                      ├─ packs.rs      包识别、安装、导出
                      ├─ loader.rs     NeoForge/Forge/Fabric/Quilt
                      ├─ java_install.rs
                      ├─ server_sync.rs
                      ├─ version.rs / launch.rs / arguments.rs
                      └─ auth.rs / server_account.rs
                           └─ mossbridge-protocol

tools/launcher-cli ──直接调用──> launcher-core
tools/server-cli   ──使用──────> mossbridge-protocol
server-bridge      ──HTTP/CLI──> tools/server-cli
```

当前 Tauri 命令层仍承担一部分实例编排、整合包门户和启动编排，因此它不是完全“薄适配层”。这是现状，不应在文档中假装已经存在独立的通用应用服务层。

## 4. 当前状态、部分实现与规划

| 能力 | 当前状态 | 代码证据/说明 |
|---|---|---|
| Rust workspace 与三端共享协议 | 已实现 | `Cargo.toml`、`crates/launcher-core`、`crates/mossbridge-protocol` |
| Tauri 2 + React 19 + Vite | 已实现 | `src-tauri/`、`src/`、`package.json` |
| Java 检测与 Temurin JRE 安装 | 已实现 | `crates/launcher-core/src/java.rs`、`java_install.rs` |
| 原版版本安装与启动 | 已实现 | `version.rs`、`launch.rs`、`arguments.rs` |
| Minecraft 版本目录与缓存 | 已实现 | `version_catalog.rs`；读取 Mojang `version_manifest_v2.json`，临时文件 + `sync_all` + 原子替换，缓存损坏/离线回退，读取本地版本 Java 要求 |
| 加载器版本目录 | 已实现 | `loader_catalog.rs`；Fabric/Quilt/Forge/NeoForge 官方元数据、兼容筛选、稳定/测试分类与推荐版本 |
| NeoForge/Forge/Fabric/Quilt | 已实现（精确版本流程） | `loader.rs`；具体函数，不是 `LoaderProvider` trait |
| 本地模组管理 | 已实现 | `mods.rs`；只读 JAR 元数据，启用/禁用通过安全重命名，添加/删除受路径与所有权限制，不执行 JAR |
| Modrinth 浏览与安装 | 已实现 | `modrinth.rs`、`src-tauri/src/library.rs`、`ModrinthBrowser.tsx`；搜索、兼容版本、递归必需依赖、冲突/环检测、SHA-512 优先、事务安装与 ownership |
| 无服务器普通实例 | 已实现（创建与启动路径） | 创建向导允许空服务器；空地址关闭 `autoJoin`；前端跳过服务器探测；启动参数只在 `autoJoin` 为真时启用 quickPlay |
| Modrinth、CurseForge、MultiMC、Prism、HMCL 和完整 ZIP 导入 | 已实现 | `packs.rs` 共用安装事务 |
| 服务器同步与 SHA-256 校验 | 已实现 | `server_sync.rs`；校验清单后通过事务写入 |
| 文件事务与失败回滚 | 已实现 | `transaction.rs`；整合包和服务端同步调用 `FileTransaction::recover` |
| 任务运行时、任务 ID、取消令牌 | 已实现 | `task.rs`；Tauri 命令可查询/取消 |
| InstallPlan 与依赖任务图 | 已接入服务器同步、原版、加载器和整合包 | `plan.rs`、`server_sync.rs`、`runtime_install.rs`、`packs/install.rs` |
| 统一下载器 | 已实现（部分调用点接入） | `download.rs`；Java、服务器同步、Minecraft 资源、加载器安装器和整合包文件已接入；元数据/侧车请求仍部分使用旧 HTTP helper |
| Tauri 任务事件与查询命令 | 已实现 | `launcher://task`、`list_tasks`、`get_task`、`cancel_task` |
| CLI 复用核心任务和错误模型 | 已实现（过程内） | `launcher-cli` 的 `java install`、`server update`、`loader install`、`pack install/export`、`install`、`launch/run` 使用 `TaskRegistry`；`cancel_control.rs` 把 Ctrl+C/Ctrl+Break/SIGTERM 转发到注册的 `CancelToken`，等待任务进入终态后分别以 130/149/143 退出，第二次信号强制终止；JSON 成功和失败都携带任务快照；`pack inspect`、`server status`、`server sync` 接受 `--json`；任务表仍不跨进程持久化 |
| 根目录 CI 与发布校验 | 已实现 | `.github/workflows/ci.yml` |
| 完整性摘要缓存 | 已实现（服务器同步接入） | `integrity.rs`；JSON 缓存在实例根 `.mossbridge/integrity-cache.json`，常规检查可命中缓存，服务器同步检查和应用强制重算 |
| 文件所有权与增量更新 | 已实现（整合包和服务器同步接入） | `ownership.rs`；版本化 sidecar `.mossbridge/managed-files.json`，默认保护用户目录，跨所有者冲突不覆盖，未拥有文件不被自动收养 |
| 每实例 manifest 与隔离策略 | 已实现（schema v1） | `instance.rs`、`instances.rs`；保留 `instances.json` 索引，惰性迁移、损坏备份、重命名/复制/删除和外部改名发现已落地；Full 使用实例目录下的 `.runtime` 隔离 versions/libraries/assets，已有 Full 实例不会自动接管旧共享缓存 |
| SQLite | 未引入 | 当前无 `rusqlite`、无 `launcher.db` |
| typed IPC / tauri-specta | 未引入 | `src/api.ts` 为手写类型 |
| 独立 `launcher-windows` crate | 未创建 | Windows 能力在核心条件代码和 Tauri 层 |

## 5. 任务运行时（已实现）

实现位置：`crates/launcher-core/src/task.rs`。

### 5.1 数据模型

`TaskId` 是独立 newtype，不是实例 ID 或进程 ID。`TaskSnapshot` 包含：

- `id`、`kind`、`status`
- 当前 `phase`
- `completed_steps` / `total_steps`
- `completed_bytes` / `total_bytes`
- `speed_bps`
- 可选 `error`（`TaskError { code, message }`）
- `started_at_ms` / `finished_at_ms`

`TaskErrorCode` 当前包括 `cancelled`、`interrupted`、`invalid_plan`、`dependency_failed`、`network`、`timeout`、`hash_mismatch`、`size_mismatch`、`io`、`security`、`authentication`、`not_found`、`unsupported` 和 `other`。CLI 的 JSON 错误输出使用同一分类。

### 5.2 状态转换

```text
Pending ──start──> Running ──complete──> Completed
   │                  │
   │                  ├──fail───────> Failed
   │                  ├──cancel─────> Cancelling ──complete──> Completed
   │                  │                     ├──fail───────> Cancelled
   │                  │                     └──cancel─────> Cancelled
   └──cancel───────────────────────────────────────────────> Cancelled
```

当前规则：

- 终态是 `Completed`、`Failed`、`Cancelled`，不可逆。
- 重复完成、重复取消和迟到状态转换返回 false，不覆盖终态。
- 在 `Cancelling` 状态下如果工作线程报告失败，状态落为 `Cancelled`，错误信息保留用于诊断；如果不可逆提交已经完成，则 `complete()` 优先，状态落为 `Completed`。
- 未显式 settle 的 `TaskRun` 在 Drop 时标记为 `Failed/Interrupted`；如果当时正在取消，则标记为 `Cancelled`。这防止异常退出后永久停在 `running`。
- 终态后的阶段和字节更新被忽略，迟到进度不会改写已完成的快照。
- 任务注册表是内存态，进程重启后不会恢复旧任务；进程退出前的任务不能跨进程查询。

### 5.3 并发和取消

- `TaskRegistry` 使用短临界区的 `RwLock`/`Mutex`，快照克隆在锁内完成。
- `CancelToken` 基于共享 `AtomicBool`，可在下载、Java 安装、服务器同步、整合包安装等长任务中传递。
- 取消是协作式的，只在安全点检查。Minecraft 原版安装、加载器安装、整合包安装和服务器同步都有取消检查点；已经进入不可逆提交区时，取消不会再破坏提交结果。阻塞 HTTP 请求仍可能运行到请求超时后才观察到取消。
- 任务注册表默认保留最近 256 个任务；超出后优先裁剪最旧的终态任务。活动任务不会被裁剪。
- CLI 直接复用 `TaskRegistry`、`TaskContext` 和 `CancelToken`，没有另建一套任务结构。`cancel_control.rs` 在 Windows 使用 `SetConsoleCtrlHandler`，在 Unix 使用 `signal(SIGINT/SIGTERM)`；信号处理函数只写入原子状态，由监视线程取消已注册令牌。自定义处理器只为任务命令安装；`auth login/refresh`、`pack inspect`、`server status/sync`、`doctor` 等非任务命令使用操作系统默认信号终止，避免信号被吞掉后继续阻塞。第一次中断等待当前长任务返回并输出终态；Ctrl+C、Ctrl+Break 和 SIGTERM 分别映射到 130、149、143，第二次中断走强制退出路径。Windows 已用独立控制台子进程覆盖 Ctrl+C、Ctrl+Break、第二次信号和终态 JSON。

### 5.4 Tauri 集成

- `AppState` 持有 `TaskRegistry` 和兼容用的全局 `busy: AtomicBool`。
- `src-tauri/src/tasks.rs` 的 `AppTask` 把 busy 与 `TaskRun` 绑定。Java 安装、服务器同步、整合包安装和服务器整合包下载会把 `AppTask` 移入 `spawn_blocking` 闭包；即使命令 future 被中止，busy 也会保留到阻塞工作真正结束，未 settle 的 `TaskRun` 在 Drop 时落为 `Failed/Interrupted`，不会留下永久 `running`。
- 未迁移到 `AppTask` 的流程使用 `BusyGuard`（`src-tauri/src/lib.rs`）管理 busy：同步实例操作在栈上持有 guard，导出把 guard 移入阻塞闭包，启动把 guard 移入进程等待线程。guard 只在所有权结束时释放，避免提前放行第二个写入任务。
- 应用启动在数据根父级 `.mossbridge/launcher.lock` 上持有跨进程 `try_lock` 文件锁，必须先于实例索引加载成功获取；第二个启动器实例会直接报错退出，避免并发改写 `instances.json`、`launch-session.json` 或同一 pending 实例目录。锁随进程退出由操作系统释放，不使用“临时文件存在即加锁”。
- 新增命令：`list_tasks`、`get_task`、`cancel_task`。
- 新增事件：`launcher://task`，payload 是完整 `TaskSnapshot`。
- 旧事件继续保留：`launcher://stage`、`launcher://java-install`、`launcher://exited`；阶段 payload 增加可选 `taskId`，以兼容现有前端。
- 已迁移到 `AppTask` 的流程：Java 安装、服务器同步、整合包实例安装和客户端准备（`prepare-game`）。客户端准备通过 `install_loader_with_control`/`install_version_with_control` 接收取消令牌；启动、导出、实例切换等流程仍使用全局 busy，但已通过 `BusyGuard` 保证释放时机。导出尚未接入任务 ID 和协作取消。

当前前端 `src/hooks/useLauncherState.ts` 在 `busy`/`phase` 兼容层之上订阅 `launcher://task`，启动后通过 `listTasks()` 恢复未结束任务，并在活动任务存在时定期对账，防止单次终态事件丢失后永久停留在进行中。阶段事件会按当前活动任务 ID 过滤；`ActivityPage` 展示活动任务和取消按钮。任务终态只清理对应任务 ID，不会覆盖游戏 `running` 状态。`busy`/`phase` 仍是启动和部分实例操作的驱动源，任务表还不是唯一 UI 状态源。

### 5.5 CLI 输出

`launcher-cli` 的 `java install --json`、`server update --json`、`loader install --json` 和 `pack install/export --json` 输出：

```json
{
  "ok": true,
  "task": { "id": "...", "status": "completed", "...": "..." },
  "result": {}
}
```

失败时输出 `{ "ok": false, "error": { "code": "...", "message": "..." } }`，错误码来自 `TaskErrorCode`，文本模式继续写 stderr。退出码为成功 0、普通失败和用法错误 1、协作取消 130；尚未进一步细分用法错误和运行时错误。

## 6. InstallPlan 与任务图（已实现，部分接入）

实现位置：`crates/launcher-core/src/plan.rs`。

`InstallStepKind` 当前支持：

- `Detect`
- `EnsureBase`
- `EnsureLoader`
- `Download`
- `Extract`
- `Apply`
- `Verify`
- `Commit`

每个 `InstallStep` 具有稳定 ID、类型、依赖列表、最大重试次数、动作和进度/错误快照。`InstallPlan::validate()` 检查：

- 空 ID、非法 ID 和重复 ID
- 未知依赖
- 自依赖
- 依赖环

`InstallPlan::run()` 会并行运行所有依赖已完成的 ready 步骤；某个步骤失败后，未执行的 pending 步骤标记为 `Skipped`，并返回 `PlanError::Execution`。每个步骤通过共享 `TaskContext` 观察取消请求。

当前接入情况：

- `server_sync.rs` 使用 `detect → 每文件 download → verify → commit` 的 `InstallPlan`；文件写入仍由外部的 `FileTransaction` 包裹，失败或取消会回滚整个同步。同步开始时会先执行 `FileTransaction::recover`，即使本次清单没有更新也会恢复上次中断事务。
- `packs/install.rs` 让桌面导入、增量更新、CLI 安装共用 `pack-inspect → pack-resolve → pack-compare → pack-download → pack-extract → pack-verify → pack-commit`。桌面端在解析阶段等待受限文件，期间不持有写入事务。下载、解压、校验、实例标记和归属记录共享一个事务，提交失败时随计划状态一起回滚。兼容旧回调的底层函数按同一顺序调用各步。
- 桌面增量更新通过 `update_pack_planned` 在 `pack-compare` 后插入 `pack-backup`。快照回调在新事务开始前执行，失败或取消不会进入写入步骤。单独变更整合包来源版本也保留快照。没有可应用的变更时跳过快照写入和归属记录持久化，仍执行最终摘要校验。
- 整合包的下载替换、本地补件、覆盖文件和删除复用 `prepare_pack_path`。新增路径必须仍为空，替换或删除已有文件时在事务移走原文件后再次检查其 SHA-256。摘要不符时撤销已执行的写入，保留并发保存的内容。
- 新实例快照的 `packFiles` 标志开启常规目录之外的整合包文件回退。根据归属记录逐文件复制到快照内部的 `pack-files/`，避免与快照元数据重名。预览令牌、去重、内容摘要、恢复校验都覆盖这份文件清单。恢复取旧版与当前受管路径的并集，不递归替换这些路径的父目录。无标志的旧快照保持原范围。
- `integrity::ordered_file_checks` 将独立检查分给最多四个线程，按输入顺序合并。比对阶段共享 ZIP 目录，每个线程独立解压并计算 SHA-256。快照写入只发生在私有临时目录，候选硬链接来自已有备份或已完成的快照内文件，链接后重新读取并验证。文件树按原有深度优先顺序计算摘要，兼容旧快照。重试先比对归属记录，再核对当前文件树和上次备份，无法验证时重新备份。提交阶段并行读取文件并重算摘要，协调线程串行更新缓存和归属记录。
- `plan::run_tracked` 在依赖步骤间传递安装状态，保留错误类型和文件进度，并同步任务快照的 `runtimeSteps`。失败时后续依赖会跳过。
- `runtime_install.rs` 在桌面新建、修复、启动准备和 CLI 中执行 `detect → metadata → base → loader`。无加载器时省去末步。CLI 启动已有版本会先从本地合并继承链，无需获取远程版本清单。实例目录恢复、Java 选择、安装标记和版本切换副本的回滚仍由外层管理。
- 各步骤串行，单步内保留原有资源并发。任务快照的 `runtimeSteps` 保存当前尝试的步骤、状态和毫秒耗时，独立于资源及运行库的文件计数。计划失败后保留原始错误链。`install_recovery.rs` 让桌面安装和 CLI 安装在网络、超时或校验异常时最多追加一次整体尝试，手动取消不会触发重试。
- `loader.rs` 复用本次计划的原版结果。合并后父版本、资源索引 ID 和合法 SHA-1 一致，且索引文件再次通过校验时，跳过资源对象的重复遍历。没有跨任务缓存。客户端、依赖和日志配置仍独立校验，加载器事务在校验成功后提交。

## 7. 统一下载器（已实现，部分调用点接入）

实现位置：`crates/launcher-core/src/download.rs`。

`DownloadItem` 当前字段：

- 安装根目录和相对目标路径
- 资源类型：Java、加载器安装器、整合包文件、服务器文件、整合包归档、Minecraft 元数据等
- 有序候选 `DownloadSource` 列表
- 资源类型标记：官方、服务器、镜像、直链
- 期望大小、SHA-256、可选 SHA-512、兼容旧上游的 SHA-1
- 是否允许覆盖、是否标记为可执行文件
- 重试次数、请求超时、最大字节数

下载行为：

- Minecraft 通过 `game_sources/health.rs` 在进程内按资源类别记录耗时、吞吐量、失败率。自动模式分配不同文件给官方源和 BMCLAPI。首次失败冷却 5 秒，连续失败或摘要错误冷却 45 秒。冷却期后用实际下载请求探测恢复。仅官方模式跳过镜像。Java、服务器同步或整合包由各调用方提供候选 URL。
- 4xx（除 408/429）视为永久失败，不重试；5xx、408、429 可重试。重试等待期间可取消。
- 目标文件已存在时会先做大小与摘要校验；校验过程同样响应取消。0 字节文件可以正常下载、缓存重用并通过 SHA-256 校验。
- 响应流式写入同目录临时文件，完成后校验大小和摘要，再用备份替换目标文件。原文件在新文件验证前不变。
- `download/resume.rs` 只为显式启用、有摘要、无自定义请求头、来源均为官方或镜像的文件保留断点。已知大小低于 1 MiB 时不启用。断网、超时或取消后，下次按摘要查找并锁定可用前缀。校验 206 的偏移、结束位置与总长度，合并后重新计算完整摘要。200 按完整文件接收，416、范围不符或合并后摘要错误会回退完整请求。
- `src-tauri/src/library/recovery.rs` 为可恢复的游戏安装错误提供一次额外重试。实例持久化安装状态，重启后由用户确认继续。任务快照的 `recovery` 记录换源成功次数、续传复用字节和损坏文件替换数。
- 重定向按跳校验：任一跳从 `https://` 降级到 `http://`、目标带凭据或不是 HTTP(S) 都会被拒绝；默认客户端和服务器整合包下载客户端都使用该策略。
- 返回 `DownloadReport` 或 `DownloadFailureReport`，记录每个 URL 的来源、尝试次数、耗时、字节数、失败类别和错误。
- 取消、超时、网络、HTTP 状态、大小、哈希、I/O、安全错误都有独立分类。

已接入的调用点：

- `java_install.rs`：Temurin JRE 下载。
- `server_sync.rs`：服务器清单文件下载。
- `packs.rs`：Modrinth/CurseForge 文件下载；Modrinth 保留全部候选下载 URL。
- `modrinth.rs`：Modrinth 模组文件下载，优先 SHA-512；候选 URL、大小、取消和逐次失败报告复用 `DownloadItem`，提交仍由 `FileTransaction` 完成。
- `version.rs`：Minecraft 客户端 jar、资源对象、运行库、日志配置和原生库文件通过同一 `DownloadItem` 下载并校验；版本 manifest 与部分 SHA-1 侧车仍是元数据请求。
- `loader.rs`：NeoForge/Forge 安装器和 Fabric/Quilt 运行库 artifact 使用统一 `DownloadItem`；加载器 SHA-256 侧车查询仍是独立 HTTP 请求，Forge 安装器不再回退 SHA-1。
- `src-tauri/src/pack_portal.rs`：服务器整合包归档下载使用统一下载器；整合包目录 JSON 请求仍是独立 HTTP 请求。

尚未接入统一下载器的调用点：

- `version.rs`：版本 manifest、加载器/资源元数据和 `fetch_maven_sha1` 等少量侧车请求仍使用 `http.rs` helper；`install_version_with_control`/`prepare_local_version_with_control` 已支持阶段级取消。
- `loader.rs`：`fetch_sha256` 和部分元数据请求仍使用独立 HTTP helper；Forge/NeoForge 安装器强制 SHA-256，安装器子进程轮询支持取消并终止子进程。
- `src-tauri/src/pack_portal.rs`：服务器整合包目录请求仍使用 `reqwest::blocking::Client`，不是 `DownloadItem`。
- `server_account.rs`：账户皮肤下载仍是独立小型内存下载。

这些调用点必须逐步迁移，不能声称“所有下载已统一”。

## 8. 完整性与文件事务

### 8.1 当前安全能力

- 路径防护：`crates/launcher-core/src/paths.rs::safe_destination` 拒绝绝对路径、`..`、Windows 盘符/UNC 片段、符号链接/Windows reparse point 父级和目录目标；`safe_absolute_directory` 用于实例、natives 和受控绝对目录，逐级拒绝符号链接与 Junction；`transaction.rs` 对事务目标再次限制在根目录内并拒绝符号链接/reparse point 父级。
- 保留路径：`paths::is_reserved_instance_path` 禁止远程清单、整合包文件和 overrides 覆盖 `versions`、`libraries`、`assets`、`.mossbridge`、`.mossbridge-tx`、运行时目录、日志、存档和启动器账户文件。完整实例 ZIP 中这类条目会被跳过，远程文件清单中出现则直接拒绝安装。
- ZIP 处理：`packs.rs` 对条目路径、重复/大小写冲突、符号链接、Windows 保留设备名、解压大小/条目数量进行校验；不执行包内程序。
- 摘要：服务器清单和服务器文件使用 SHA-256；CurseForge 的部分上游身份使用 SHA-1 仅用于兼容上游元数据，不能替代服务器 SHA-256 校验。
- 事务：`FileTransaction` 在根目录下通过 `safe_directory` 创建 `.mossbridge-tx/<label>-<pid>-<nanos>`，先持久化 journal 与备份状态，再备份已有目标，成功 commit 清理，失败/Drop 逆序回滚；`.mossbridge-tx`、目标父链或备份目录为符号链接时 fail-closed。同一根目录通过 `.mossbridge-tx/root.lock` 的跨进程文件锁串行化事务；`FileTransaction::new` 会先自动恢复遗留事务，再创建新事务。
- 恢复：整合包安装、加载器安装、服务器同步和实例加载都会调用 `FileTransaction::recover`；服务器同步的空更新路径也会先恢复。实例加载会对每个实例根尝试恢复，失败只记录警告，后续写入仍会在 `FileTransaction::new` 处 fail-closed。Java 安装使用 staging/backup，不具备同等的启动时恢复入口。

#### 整合包解压与写入

- `packs/extract.rs` 按条目数和可用处理器分配 1 至 4 个工作线程。线程共享 ZIP 中央目录和同一个文件句柄，各自维护读取位置，只有定位和读取压缩数据时持锁。每个线程复用 128 KiB 缓冲区，分块检查取消和长度，读到条目结束以验证 CRC。
- 只允许工作线程在当前事务的 `incoming` 下创建新文件。各文件单独执行 `sync_all`。完成队列容量与线程数量相同，只传递索引、结果和路径。协调线程负责上报进度、检查目标、备份和提交。取消或失败后先关闭队列并等待线程退出，再释放事务。
- 无历史归属记录的空目录允许按顶层目录发布。只有调用方明确指定新实例时才允许预置世界和选项。已有目录的更新仍按文件记录事务，改动文件在备份后再次核对 SHA-256。事务日志使用兼容的紧凑 JSON，临时文件落盘后直接替换旧检查点。

### 8.2 完整性缓存（已实现）

实现位置：`crates/launcher-core/src/integrity.rs`，缓存文件为实例根下的 `.mossbridge/integrity-cache.json`。

- `IntegrityRecord` 保存相对路径、文件大小、修改时间、Windows 创建时间标识、SHA-256 和更新时间。
- 检查分为存在、大小、缓存摘要命中、重新计算 SHA-256 四级；`IntegrityMode::RequireRehash` 会跳过缓存并强制重算。
- 服务器同步的“检查”和“应用”路径都使用 `IntegrityMode::RequireRehash`，对每个文件重新计算 SHA-256；缓存不能替代服务器安全校验，也不能作为启动门禁的唯一依据。
- 缓存写入使用同目录临时文件、`sync_all` 和 rename；JSON 损坏或 schema 不匹配时丢弃并重建。
- 路径必须是通过校验的相对路径；父级符号链接、绝对路径、盘符和 `..` 都会被拒绝。
- 文件删除、截断、大小变化、同大小内容变化和替换都会使记录失效或重新计算。缓存只保存摘要，不改变 `FileTransaction` 的回滚语义。
- 运行时目录的 `.mossbridge/asset-integrity-v1.json` 只记录按 SHA-1 命名的资源对象。准备和启动时检查安全路径、大小、修改时间（保留文件系统提供的精度）和平台文件标识。安装与修复强制验证，客户端、运行库、加载器、资源索引和服务器文件均不走该快速路径。缓存不用于判断文件来源是否可信，时间戳和大小相同的内容变更可能需要主动修复才能发现。
- 游戏目录的 `.mossbridge/pack-integrity-v1.json` 仅在文件归属、目标摘要、历史应用摘要和文件标识一致时加速整合包比对。覆盖和删除前仍复核，提交归属记录前重新计算摘要。缓存仅在事务成功后持久化，写入失败不撤销已完成的安装。任务通过 `recovery.cachedFiles` 报告复用次数。

### 8.3 已存在的边界和未完成项

- `FileTransaction` 现在先持久化 journal 条目，再移动/复制备份，并在备份失败时撤销该条目。如果进程在“journal 已写入、备份尚未创建”时崩溃，恢复会跳过缺失的备份，保留原目标文件；如果崩溃发生在 journal 替换窗口，恢复会读取已写入的 `journal.json.tmp-*`。日志中的目标和备份路径会重新校验，越界路径、符号链接和非法备份名会被拒绝。
- 回滚在恢复每个目标前先把对应 journal 条目的 `restore_started` 持久化；崩溃在“备份已移回目标、事务日志尚未清理”窗口时，下一次恢复可以幂等完成，不会因为目标已存在而误判为损坏。缺失备份且没有恢复标记的条目仍然 fail-closed。
- 同一事务根由 `.mossbridge-tx/root.lock` 跨进程排他锁保护；第二个并发事务会失败，不会覆盖活动事务。`commit()` 会先写入 `committed` 标记再清理事务目录。如果清理阶段崩溃或被文件锁阻断，恢复只会尝试删除该已提交事务，不会把已经成功应用的文件回滚；删除失败会保留目录并在下次恢复重试，不再阻塞同一实例的新事务。提交标记写入失败时事务仍按未提交处理并回滚。
- 保留式备份先复制到临时文件、对该临时文件 `sync_all()`，再重命名，避免半份备份被当成有效回滚数据。
- `FileTransaction::recover` 采用 fail-closed：日志不可解析、只有备份但没有日志，或回滚失败时返回错误并保留事务目录，调用方必须中止本次安装/同步，而不是继续覆盖未知状态。
- 服务器同步在写入前会重新计算每个文件的 SHA-256，不依赖大小或缓存。
- 完整性缓存已接入服务器同步、原版资源与整合包比对，各自使用独立缓存文件。
- 整合包导出已使用同目录临时文件 + `<目标>.previous` 备份替换，并在下次导出开始时恢复遗留备份；Java staging 和服务器同步单文件替换的崩溃恢复窗口仍未完全统一。

### 8.4 文件所有权与增量更新（已实现）

实现位置：`crates/launcher-core/src/ownership.rs`；版本化 sidecar 为游戏根下的 `.mossbridge/managed-files.json`。

- `ManagedFileRecord` 保存相对路径、来源、所有者、期望 SHA-256、上次应用 SHA-256、更新时间和保护策略。sidecar 写入使用临时文件、`sync_all`、rename，并在 `FileTransaction` 内通过 `persist_in_transaction` 与数据文件一起提交或回滚。
- `build_update_plan` 分类新增、内容变化、删除、用户修改、额外文件和冲突。规划阶段只读取文件，不创建目录；路径必须通过保留路径和根目录校验，父级符号链接/reparse point 会被拒绝。
- 默认保护 `config`、`defaultconfigs`、`resourcepacks`、`screenshots`、`logs`、`saves`；受保护目录中的现有文件不会被静默覆盖或删除，保护前缀可由 `UpdateOptions` 配置。
- 只有启动器记录为当前所有者、且当前内容仍等于 `applied_sha256` 的文件才会自动删除。用户修改过的文件、其他所有者的文件和未知额外文件都会保留。
- 若路径已由其他所有者记录管理，新来源得到 `Conflict`，不会覆盖文件，也不会转移记录。未拥有但与期望内容完全相同的文件只标记为 `Unchanged`，不会被写入 ownership 记录，因此后续清单删除不会删除用户文件。
- 没有 ownership 记录的旧实例是保守模式：已存在的同名文件被视为冲突并保留，不会被自动收养或删除；新文件安装后再建立记录。
- 整合包安装（Modrinth/CurseForge/完整 ZIP）和服务器同步共用同一更新计划与 sidecar。服务器同步的检查/应用仍强制重算服务器清单要求的 SHA-256，不信任缓存或大小。
- 整合包所有者标识使用稳定来源：Modrinth 使用 project ID，CurseForge 使用排序去重后的 project ID 集合（空集合回退到规范化 ZIP 内容摘要），完整 ZIP 使用规范化包内容 SHA-256；服务器自定义包使用 `pack:source:<规范化服务器 CLI 地址>:<server-pack-id>`，因此同一文件名来自不同服务器站点不会共享 owner。显示名称只用于界面和诊断，不参与所有者身份。旧 sidecar 的 `pack:<display name>` 会单向迁移到 `pack:legacy:<token>`，无法确认来源时保留并保护文件；同一显示名、不同来源 ID 的包不会互相覆盖。

## 9. 整合包、加载器和启动

### 9.1 整合包

`packs.rs` 当前支持：

- Modrinth `.mrpack`：读取 `modrinth.index.json`，解析版本、加载器、文件哈希、候选下载 URL、`env` 和 `overrides`。
- CurseForge：解析 `manifest.json`，安装时通过官方接口或 MCIM 解析 `projectID/fileID`，校验项目类型、文件身份、大小、SHA-1 和下载 URL。
- MultiMC/Prism：读取 `mmc-pack.json` 和 `instance.cfg`，导入受支持的客户端目录，不执行配置中的命令字段。
- HMCL 导出包通过 modpack.json 和 minecraft/pack.json 推断环境，复用完整实例 ZIP 导入。
- 完整实例 ZIP：识别 `minecraft/`、`.minecraft/` 或单层根；跳过运行库、资源、日志、存档和个人设置；未知版本或加载器时阻止安装。

在线目录使用 content.rs 的 modpack 类型，不依赖当前实例。下载前重新核对项目、文件 ID、来源和发布限制。下载只写入缓存并检查包格式，确认后才提交安装。桌面端将缺件清单放在任务快照的 pendingFiles 中，等待时不打开文件写入事务。CLI 不等待用户交互。

首次安装到空目录时，先写入事务私有目录 incoming，再按顶层目录登记并提交。已有实例仍逐文件记录回滚信息。显式更新会计算覆盖文件的 SHA-256，并复用清单摘要校验匹配的远程文件，以跳过相同内容。

安装入口会调用 `FileTransaction::recover` 并使用事务。整合包内容不会执行程序；下载文件通过统一下载器或现有的受控 HTTP helper 获取。

原生 `server-pack.json` 不是当前实现格式。当前服务器发布使用 `mossbridge-protocol::ServerManifest` 输出 `manifest.json`；整合包侧使用 `.mrpack` + `overrides/.mossbridge/server.json`。架构旧稿中的 `server-pack.json` 属于未实现设计。

### 9.2 加载器

版本切换由 `library/migration.rs` 处理。预览与安装复用同一组选项和备份目录遍历器，SHA-256 校验覆盖源环境、目标环境、文件名和内容。只迁移所选的顶层模组 JAR 与 `.jar.disabled` 文件、`config`、`defaultconfigs`、`resourcepacks` 和 `shaderpacks`。复制完毕后在目标目录重新分析模组依赖。

副本复用已有的待安装标记和失败清理机制。运行文件安装成功后才清除标记，中断后的启动恢复会识别未完成的目录。原实例不会作为写入目标。启动内存偏好按新实例 ID 保存，其他启动参数和服务器配置不随副本迁移。


`loader.rs` 当前使用具体函数：

- Vanilla：Mojang version JSON、client jar、libraries、assets、arguments。
- Fabric/Quilt：官方 meta profile，再复用本地版本准备。
- NeoForge/Forge：官方 installer 的 headless `--installClient`；安装器必须取得并校验 SHA-256，获取失败时不回退到 SHA-1。版本目录和 `launcher_profiles.json` 纳入事务。
- NeoForge 从安装清单和启动清单中提取支持的依赖。针对 [LegacyInstaller 的映射缓存](https://github.com/neoforged/LegacyInstaller/blob/main/src/main/java/net/minecraftforge/installer/actions/PostProcessors.java)，将 Mojang 清单校验通过的映射放入单独的临时 ZIP，以类路径资源方式提供。安装器可跳过 `DOWNLOAD_MOJMAPS` 的重复网络请求，原安装器保持不变。

当前没有 `LoaderProvider` trait。规划中的 trait 必须建立在现有具体函数和 `InstalledVersion` 上，而不是虚构已存在的统一接口。

### 9.3 启动

`launch.rs` 的 `PreparedLaunch` 包含 Java、JVM 参数、主类和游戏参数，`launch()` 负责创建进程。它不等于旧架构文档中的完整 `LaunchPlan`（后者还计划显式包含 classpath、natives、assets 和环境）；当前启动通过现有版本对象和路径解析完成。

Tauri 启动前会验证服务器账户/设备证明、刷新微软令牌、同步 `options.txt` 游戏偏好，并生成 `--quickPlayMultiplayer` 或服务器参数。`BusyGuard` 会随 `Child` 移入进程等待线程，游戏退出后才释放 busy；随后发送带 `pid` 和 `startedAt` 的 `launcher://exited`。

### 9.4 版本目录、模组与 Modrinth

桌面启动前通过 `diagnosis::inspect_launch_mods` 读取当前实例的启用文件与兼容性报告。缓存仅保留最近一次检查，键包含实例、环境、模组路径、大小与修改时间。任务页手动检查强制重新扫描。原实例退出码正常、无崩溃证据且清单未变化时，原子更新实例状态目录下的 `.mossbridge/last-clean-mods.json`。清单只保存文件路径、模组 ID、版本、摘要和环境标识。

副本预览与启动都使用同一份 `LaunchIndex` 计算新增阻断项。后端只接受当前清单中的文件，复制时检查路径、链接、文件变化与摘要。排查副本使用临时游戏目录，保留运行库引用，跳过服务器账户、自动进服、原存档备份和性能历史写入。子进程退出后先分析副本日志，再清理目录。出现新存档或无法确认存档目录为空时保留副本。副本提供文件隔离，不是操作系统沙箱。

创建普通实例时，`CreateInstanceDialog.tsx` 通过 Tauri 命令读取真实目录，而不是使用硬编码版本列表：

- `list_minecraft_versions` 调用 `version_catalog.rs` 读取/刷新 Mojang `version_manifest_v2.json`；缓存位于数据根下的 `catalog-cache/`，写入使用临时文件、`sync_all` 和原子替换。网络失败时可以返回过期缓存并标记 `stale`；损坏缓存会被丢弃重建。
- `list_loader_versions` 调用 `loader_catalog.rs` 获取与所选 Minecraft 版本兼容的 Fabric、Quilt、Forge、NeoForge 版本；界面默认优先稳定/推荐版本，同时允许手动选择其他兼容版本。Vanilla 不需要加载器版本。
- `get_minecraft_version_java_major` 读取对应版本 JSON 的 `javaVersion.majorVersion`，只用于界面提示和兼容性检查，不伪造未知 Java 要求。
- 创建成功后 `create_game_instance` 立即在后台任务中调用现有 `install_version_with_control` 或 `install_loader_with_control`，不是只写一条实例记录。

本地模组管理由 `mods.rs` 和 `InstanceModsDialog.tsx` 提供：

- 扫描实例自己的 `mods/` 目录，只读取 `fabric.mod.json`、`quilt.mod.json`、`META-INF/mods.toml`、`META-INF/neoforge.mods.toml`；解析失败时保留文件名回退，不执行 JAR。
- 启用/禁用通过 `.jar.disabled` / `.disabled` 安全重命名；删除和添加受相对路径、符号链接/reparse point、大小上限及 ownership 记录约束。
- 所有操作都使用 `instanceId` 定位实例目录，不依赖“当前激活实例”的隐式状态。

Modrinth 浏览和安装由 `modrinth.rs` 与 `src-tauri/src/library.rs` 提供：

- 搜索固定 `project_type:mod`，并附加所选 Minecraft 版本、加载器和客户端适用性 facet；分页和排序参数经过长度/范围校验。
- 安装前从具体版本元数据重新验证游戏版本、加载器和版本类型，不直接使用项目全局最新版本。Release 默认允许，Beta/Alpha 需要用户显式选择。
- 依赖解析支持 required 递归、精确版本、optional/embedded 报告、incompatible 阻断、去重和环检测；缺依赖或冲突时生成阻断计划。
- 下载优先使用 Modrinth 返回的 SHA-512，兼容 SHA-1，但写入 ownership 时统一记录 SHA-256；下载先进入实例内 staging，再通过 `FileTransaction` 提交。失败或取消不会留下半安装目标，也不会改写 ownership。
- Modrinth owner 使用 `modrinth:<project_id>`，来源使用 `modrinth:<version_id>`；显示名称不参与文件所有权身份。

当前仍未实现“已有实例切换 Minecraft 版本/加载器”的专门界面、Modrinth 已安装模组的自动更新检查，以及“打开模组所在目录”的系统集成入口；这些不应被描述为已完成。

## 10. 实例与持久化状态

### 10.1 当前实例模型

实例管理器仍在 Tauri 层：`src-tauri/src/instances.rs`。

- 索引文件：数据根目录父级的 `instances.json`。
- 每实例 manifest：实例目录内 `.mossbridge/instance.json`，schema 版本为 1；`crates/launcher-core/src/instance.rs` 负责读写和字段校验。
- 默认实例 ID：`default`；默认实例的游戏根是 `%APPDATA%\Mossbridge\minecraft`，其 manifest 标记为 `shared`，不会再被显示成 Modded。
- 新实例目录：`%APPDATA%\Mossbridge\instances\<instance-id>`。Modded 实例在这里保存游戏数据，运行时缓存仍共享 `versions`、`libraries`、`assets`；Full 实例在这里保存游戏数据和 `.runtime` 下的运行时缓存；Shared 实例只在这里保存实例 metadata，游戏根使用共享安装根。
- 索引职责：只保存稳定实例 ID、显示名、服务器地址、自动加入、版本/加载器镜像字段和可选目录项；索引不是设置的全部来源。
- manifest 职责：保存实例 ID、名称、Minecraft 版本、加载器、服务器、自动加入、账户引用、Java、内存、JVM 参数、游戏参数、隔离模式、受管理文件版本和创建/更新时间。索引与 manifest 同时存在时，加载阶段以 manifest 为非运行期设置的权威来源，并把可镜像字段写回索引。
- 当前操作：列出、切换、创建、重命名、复制、删除、更新运行时元数据、按实例 ID 更新服务器地址和自动直连。`rename_instance`、`copy_instance`、`delete_instance` 已注册为 Tauri 命令，实例列表已提供重命名、复制、删除对话框，并展示目标游戏根、运行时根和隔离模式；复制会生成新实例 ID，Shared 复制只复制实例 metadata，不复制共享游戏根。
- 服务器地址和自动加入是两个独立操作：空地址会把 `autoJoin` 关闭；保留非空服务器地址时可以单独切换自动加入。前端创建向导、服务器设置页和 `InstancesPage` 都通过实例 ID 更新指定实例，不把“正在浏览的实例”误当成启动目标。
- 新建实例向导提供“下载游戏 / 导入整合包 / 从服务器获取”三种来源。下载游戏使用真实 Mojang/加载器目录，默认创建无服务器绑定、标准隔离实例；整合包内置服务器地址会预填，但可显式清空拒绝绑定；`autoJoin` 由复选框单独控制。
- 常规实例和服务器实例共用同一模型；服务器地址只是实例清单中的一个字段，不引入第二套实例类型。

`instances.json` 和 manifest 写入都使用临时文件 + `sync_all` + 重命名；索引失败路径会恢复内存中的旧记录/active ID。索引损坏时先备份为 `instances.json.corrupt-*`，再扫描 `instances/` 下合法的实例目录恢复记录。扫描只接受直接子目录，跳过符号链接/reparse point；每个目录优先使用经过校验的 manifest ID 和设置，没有可读 manifest 时才退回目录名。恢复后会重新校验目录唯一性，旧版本可能留下的“两个 ID 指向同一目录”别名会被确定性移除，避免删除任一记录时误删另一个实例的数据。

manifest 损坏时会尝试保留为 `.mossbridge/instance.json.corrupt-*` 并根据索引重建；如果备份操作失败，加载器不会覆盖原 manifest，而是保留原文件、记录可诊断错误并从索引读取运行期设置。manifest ID 与目录/索引不一致时同样先备份。若 manifest 的 `schemaVersion` 不是当前支持的 1，加载器不会把它当成损坏文件覆盖，而是保留原文件、记录可诊断错误并从索引读取运行期设置。实例加载会对每个实例根执行 `FileTransaction::recover`；恢复失败的实例记入本次加载的失败集合，启动/准备运行前还会再次对实例根执行 `recover` 并 fail closed，避免在部分应用的文件上启动游戏。加载时无法自动恢复的 pending 整合包、事务或目录清理问题通过 `InstanceList.recoveryIssues` 返回实例 ID、目录和错误详情，`InstancesPage` 会显示这些诊断；单个实例的 manifest 重建错误通过 `manifestError` 保留并展示。

外部重命名实例目录后，加载器根据目录内 manifest ID 找到唯一候选并更新索引的目录项；旧路径若残留空目录或不可读 manifest，不再阻止该恢复。外部创建、没有索引记录的目录不会在正常加载时被接管；只有索引损坏的恢复路径才会扫描 manifest，且不会接管 reparse point、重复 ID 或已被其他记录占用的目录。

隔离模式当前通过游戏根选择实现：

- `shared`：实例元数据保存在 `instances/<id>`，游戏根为共享安装根；不要与默认实例同时写入同一套 mods/config。
- `modded`：实例目录作为独立游戏根，`versions`、`libraries`、`assets` 仍共享。
- `full`：独立游戏根为实例目录，运行时根为实例目录下的 `.runtime`；`versions`、`libraries`、`assets` 和实例运行时事务都使用该私有根。已有 Full 实例首次升级后使用空 `.runtime`，需要重新下载运行时资源，不会自动接管共享缓存。

整合包门户创建实例时写入实例目录内的 `.mossbridge/pack-install.pending`。安装成功时，`.mossbridge/pack-install.complete` 由安装事务的 commit hook 在 `commit()` 前写入，因此它会和安装文件一起提交或回滚。启动加载实例索引时扫描 pending 标记：只有 pending、没有 complete 的实例视为中断安装；先对实例根执行 `FileTransaction::recover`，恢复失败时只把实例从索引隐藏并保留目录，恢复成功时先移除索引记录并原子 `persist()`，之后才把目录 rename 到 `.mossbridge-trash-*` 并删除；后续启动继续清理遗留目录。pending 与 complete 同时存在时，complete 是成功权威标记：先移除 pending，只有 pending 移除成功后才移除 complete；若 pending 移除失败则保留 complete，避免下次启动把已提交实例当成 pending 删除。若该实例的事务恢复失败，即使两个标记都存在也不会提升为成功实例，而是从索引隐藏并保留目录。安装成功后的完成标记清理失败会回滚新建实例并返回错误，而不是报告一个可能在下次启动消失的成功。共享实例与默认实例共用游戏根，而 pending/complete 标记属于实例私有状态，因此共享实例被明确拒绝启动 pending 整合包安装。Tauri 的服务器同步写入口也会拒绝 Shared 实例（以及游戏根等于安装根的实例），并提示改用 modded/full；只读同步检查仍会报告它检查的是共享根。CLI 的 `server update` 直接接受显式 `--root`，在写入前打印目标根和更新计划。

用户删除实例时，索引移除和待删除目录会先原子写入 `pendingDeletions` tombstone，再尝试 quarantining/删除目录。目录被文件锁或 reparse point 阻止时，实例不会再出现在列表中，tombstone 会在后续启动重试；删除 reparse point 本身会被拒绝，不会跟随到外部目标。

### 10.2 其他状态

- 前端设置：`src/lib/settings.ts` 使用浏览器 `localStorage`，不是 `config.json`。
- 微软账户：`auth.rs` 使用系统 keyring 保存 refresh token 和公开档案；不写普通 JSON。
- 私服账户：`server-accounts.json` 保存元的账户记录；设备令牌/CLI 访问密钥使用系统 keyring。
- Java：受管运行时位于数据根父级的 `java/runtime/temurin-21`（当前流程），不在游戏目录内。
- 任务：仅内存；没有持久队列或重启恢复。

### 10.3 迁移和外部目录改名

默认数据根支持从旧 `%APPDATA%\MCLauncher` 迁移到 `%APPDATA%\Mossbridge`，并且不会覆盖已存在的新目录。目标父目录不存在时会优先整体重命名旧父目录，因此默认游戏根、`instances.json`、`instances/`、受管 Java、`server-accounts.json` 和 `launch-session.json` 会一起迁移；目标父目录已存在时只迁移缺失条目，默认游戏目录迁移失败则继续使用旧游戏根。

实例目录被外部改名后，管理器会读取改名目录内经过校验的 manifest ID，并在唯一匹配时更新索引目录项；不会把任意未索引目录当成实例接管。索引损坏时的恢复只使用直接子目录、合法 manifest 和非 reparse point 路径。

## 11. 账户、服务器接入和 CLI

[V2 服务协作协议与实现边界](protocol/README.md) 单列维护。当前可用 `mossbridge-server serve --server-id <uuid>` 和 `launcher-cli server discover <origin>` 做公开发现。准入函数只处理已验证的事实，发布计划只读取本地快照。以下私服账户与同步仍使用 V1。V2 会话、私有分发、游戏端强制校验与诊断上传尚未接入。

- 微软账户：设备码登录、Xbox Live/XSTS、Minecraft Services；令牌保存在 Windows keyring。
- 私服账户：`offline`、`managed`、`mixed` 模式；稳定账户 UUID、设备令牌、换绑码、PNG 皮肤；`managed` 模式要求 CLI 访问密钥。
- 启动证明：设备令牌通过域分离派生 UUID v8 形式的证明，放入 `auth_uuid`；不把原始设备令牌放入命令行或 Java 环境。
- 服务器同步：优先发现服务器端 `manifest.json`，校验服务器地址、保留路径、大小、SHA-256 和下载 URL，再使用事务写入。远程清单本身及其声明的每个文件下载 URL 都只允许 HTTPS，回环地址允许 HTTP 作为本地测试例外；当前清单没有发布者签名，后续应绑定服务器公钥并对清单做 Ed25519/minisign 验证。
- `tools/server-cli`：负责服务器侧清单生成、静态 HTTP 发布、账户存储/验证；不复制客户端启动或安装逻辑。
- `tools/launcher-cli`：可独立执行认证、Java、安装、加载器、启动、包检查/安装/导出和服务器同步；已有测试覆盖参数解析、加载器别名和 JSON 错误分类。

## 12. Tauri 事件和前端状态模型

页面职责和操作规则见[启动器交互规范](interaction.md)。`src/hooks/useWorkspace.ts` 维护窗口内的导航历史、滚动位置、临时表单和通知。`ServerBinding` 按实例 ID 共享草稿，用户提交后才调用 `handleUpdateInstanceServer`。通用对话框在 `Primitives.tsx` 中统一处理焦点、层级和未保存的修改。

当前事件：

- `launcher://stage`：`{ stage, message, level, taskId? }`，兼容旧 UI；阶段字符串仍由后端生成。
- `launcher://task`：完整任务快照，供新 UI/CLI 查询模型使用。
- `launcher://java-install`：Java 下载进度和完成消息，含可选任务 ID。
- `launcher://exited`：`{ pid, startedAt, code, success }`。`startedAt` 与启动响应和活动启动会话使用同一毫秒时间戳；前端只在 `pid + startedAt` 与当前启动匹配时清理运行状态，避免 PID 复用或迟到事件清掉无关 busy。事件没有 TaskId。
- `launcher://auth-device-code`、`launcher://account-changed`：认证交互和账户变化。

前端当前主要使用 `useLauncherState.ts` 内的 React `useState` 管理 settings、busy、phase、实例、同步和账户；没有引入 Zustand、TanStack Query 或 SQLite。`ready` 阶段会回到 `idle`，同步的 `finally` 与导出的 `ready`/`error` 终态事件都会清理阶段；启动响应不会覆盖已经到达的 `running` 或 `exited` 阶段。后端把活动启动会话写入数据根父级的 `launch-session.json`：主文件写入采用临时文件 + `launch-session.json.previous` 备份，主文件缺失或损坏时会回退读取并校验 previous，恢复后重建主文件；启动器重启后用 Windows `GetProcessTimes` 校验 PID 和进程创建时间，要求创建时间存在且匹配，仅恢复仍存活的会话；恢复 live session 时会同步重建 busy，并启动周期进程监控。正常退出路径先 emit `launcher://exited`，再清理 session 和 busy，避免前端轮询先看到 null 而丢失退出事件。前端用 `pid + startedAt` 关联启动响应、活动状态和退出事件，并保留一个有界的已退出启动集合来吸收快速退出与迟到事件；这不等同于持久化 launch ID，跨进程事件协议仍未携带 TaskId。`src/api.ts` 订阅新旧事件并暴露 `listTasks/getTask/cancelTask`；前端会恢复 Java 安装、服务器同步、整合包安装和客户端准备的活动任务，并在活动任务期间定期与任务表对账，防止终态事件丢失后永久卡在 busy。启动和部分实例操作仍以 busy/phase 为主，迁移到“任务表为唯一事实来源”尚未完成。

## 13. 安全边界

- 不把 SHA-256 换成 SHA-1；SHA-1 只作为 Mojang/CurseForge 旧上游元数据的兼容校验。
- 不执行整合包、服务器包或远程包内携带的程序。
- Forge/NeoForge 是单独的受控官方安装器流程，不属于“执行包内程序”。
- 安装/下载目标必须限制在明确的游戏根或实例根内；事务目标和 ZIP 条目也做独立校验。
- 符号链接、路径穿越、Windows 保留名、大小写重复和目录/文件冲突均被拒绝。
- 下载候选源不能绕过期望 SHA-256；摘要失败不会替换目标文件。
- 服务器账户/设备令牌、更新签名私钥和发布 token 不写入仓库；CI 使用 GitHub Actions secrets。
- CSP 和 Tauri 命令白名单继续由 `src-tauri/tauri.conf.json`、capabilities 和显式 command 注册维护。

## 14. CI 与发布校验

根目录工作流：`.github/workflows/ci.yml`。

固定版本：

- Rust：`1.94.0`（锁定依赖中 `tauri-plugin-dialog 2.9.0` 的 MSRV）
- Node.js：`22.13.1`
- pnpm：`11.25.0`（`package.json` 的 `packageManager`）
- Tauri CLI：由 `pnpm-lock.yaml` 锁定为 2.13.x；工作流使用 `pnpm tauri`，不安装额外的全局 CLI

Windows job 执行：

```powershell
pnpm install --frozen-lockfile
cargo fmt --all -- --check
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
pnpm build
pnpm tauri build --no-bundle
cargo build --locked --release -p launcher-cli -p mossbridge-server
```

本地可离线执行的对应命令：

```powershell
cargo fmt --all -- --check
cargo test --workspace --offline
cargo clippy --workspace --all-targets --offline -- -D warnings
pnpm install --frozen-lockfile --offline
pnpm build
```

`cargo test --workspace --offline` 和 `pnpm install --offline` 依赖本机已有的 Cargo/pnpm 缓存；CI 首次运行需要联网下载依赖。`pnpm tauri build` 还需要 WebView2、MSVC/Windows SDK 和 NSIS。

`windows` job 只有 `contents: read`，执行 fmt、测试、Clippy、前端构建、Tauri unsigned smoke build 和未签名安装包/CLI 构建。`sign-release` 只在 `v*` tag 运行，绑定受保护的 `release` GitHub Environment，只有该 job 的签名步骤读取 `TAURI_SIGNING_PRIVATE_KEY` 和可选密码。它使用 Tauri CLI 2.13.0 的 `tauri signer sign --app-version` 生成 `.sig`，再把 Tauri 的 base64 包装解码为 minisign 文件，用 `src-tauri/tauri.conf.json` 中的公钥执行 `minisign -V` 校验；签名失败、版本绑定不匹配或安装包不匹配都会阻止后续产物生成。`latest.json` 在签名校验后生成，并校验 `version`、`windows-x86_64`、Release URL 和 `.sig` 内容；`SHA256SUMS.txt` 最后生成且不包含自身。`publish` job 只在 tag 运行，权限仅为 `contents: write`，下载已上传的 signed artifact 并再次校验 SHA-256 和 `latest.json` 后创建 GitHub Release。普通 push、PR 和无 tag 的 `workflow_dispatch` 不读取签名 secrets、不运行 sign/publish job，只上传 unsigned Actions artifact。tag 还必须指向 `origin/main` 的祖先提交。根 `windows` job 的 checkout 为执行 `git fetch origin main` 保留只读 checkout 凭据；`server-bridge`、`sign-release` 和需要 checkout 的其他发布相关 job 使用 `persist-credentials: false`。外部 action 固定到不可变 commit SHA。`plugins.updater.requireSignedVersion` 已启用，更新器会拒绝没有绑定版本的签名或版本与清单不一致的更新。

当前发布流程仍未配置 Windows Authenticode 代码签名；updater minisign 签名不能替代 Authenticode。发布环境审批、分支/tag 保护和 Environment secrets 需要在 GitHub 仓库设置中按 `docs/release.md` 配置，工作流本身无法证明这些外部保护已经启用。

工作流已用 `actionlint` 验证 YAML/表达式可解析。`server-bridge` 的 `gradlew` 在仓库中以非可执行位保存，因此 root CI 使用 `bash gradlew`，避免依赖文件的 Unix 可执行位。

发布产物：

- `Moss_<version>_x64-setup.exe`
- `Moss_<version>_x64-setup.exe.sig`
- `launcher-cli.exe`
- `mossbridge-server.exe`
- `latest.json`（仅 tag 构建）
- `SHA256SUMS.txt`

`SHA256SUMS.txt` 使用 ASCII、每行 `<64位小写SHA-256>  <文件名>`（两个空格），例如：

```text
0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  Moss_0.1.3_x64-setup.exe
```

Windows runner 需要 MSVC v143、Windows SDK 和 WebView2 Runtime；`windows-latest` 通常已包含。真正执行 NSIS bundle 时 Tauri 可能需要下载 NSIS 或使用 `NSIS_PATH`。

## 15. 规划顺序与依赖

任务运行时和统一下载器已在多个入口使用。各模块的接入进度如下。

1. 任务运行时与取消（已完成）：作为 Java、整合包、加载器和服务器同步的公共可观察基座。
2. 服务器同步、原版、加载器与整合包均使用 `InstallPlan`，文件写入保留各自的事务边界。
3. 原版资源和整合包比对可跨任务复用校验结果。服务器文件仍强制重算。
4. 文件所有权与增量更新（已实现，整合包和服务器同步接入）：记录来源、所有者、期望摘要、上次应用摘要；默认保留用户修改，只删除仍由当前所有者管理且未被修改的文件。稳定来源 ID 已覆盖 Modrinth、CurseForge、完整 ZIP 和服务器自定义包；旧显示名 owner 只作为受保护的 legacy namespace。
5. 每实例 manifest 与隔离（已实现）：保留 `instances.json` 作为索引，实例目录内 schema v1 manifest、惰性迁移、损坏备份、外部改名发现、复制/重命名/删除已落地；`full` 使用私有 `.runtime`，但旧 Full 实例不会自动接管共享运行时缓存。
6. 应用层复用（部分完成）：任务、下载、安装和事务已在 core；实例管理、包门户和启动编排仍在 Tauri 层，需逐步下沉，Tauri 保留 UI/系统集成，CLI 复用同一核心路径。
7. typed IPC、`LoaderProvider`、独立 Windows crate（规划）：在核心边界稳定后再抽象，避免先造空 trait。
8. SQLite（仅在需要时）：只有 JSON sidecar、文件事务和任务快照无法满足持久查询/历史时才引入；即使引入，也不能让 SQLite 成为跳过 SHA-256 或文件事务的理由。

## 16. 当前明确未完成

- 扩充不同磁盘与文件系统上的大型整合包性能样本。
- 所有下载调用点统一到 `download.rs`。
- 验证长时间等待受限文件后取消、断电和重新导入的真实使用场景。
- `loader-windows` 独立 crate、`LoaderProvider` trait、typed IPC/tauri-specta。
- SQLite 和持久任务队列。
- `full` 隔离的旧实例迁移策略：当前不自动采纳旧共享运行时缓存，首次启动会重新下载；需要后续提供显式迁移/校验工具。
- 已有实例的“版本与加载器”切换界面尚未实现；当前版本/加载器在创建向导中选择，之后可使用“安装/修复”准备现有运行时。
- 已安装模组列表尚未提供“检查兼容更新”和“打开所在目录”；Modrinth 搜索/安装已接入，但安装后的自动更新检查仍待实现。
- `full` 与 `modded` 的游戏数据都位于实例目录，差别只在 versions/libraries/assets 的运行时根；还不是每个实例独立下载 Java 或独立资源缓存。
- CurseForge 无 project ID 的回退 owner 由 project ID 集合决定；包新增/移除项目会改变 owner，并产生保守冲突，需要来源侧提供更稳定的 pack identity。
- 服务器自定义 pack 的 owner 已加入规范化服务器 CLI 地址；旧版本 sidecar 中的 `pack:source:<id>` 不会被自动猜测为新 owner，而是按跨 owner 冲突保留文件。需要在确认服务器来源后做显式迁移，不能为了自动更新而静默接管旧文件。
- 前端完全由任务表驱动（启动和部分实例操作仍依赖 busy/phase）；`exited` 事件仍没有 TaskId，当前用 `pid + startedAt` 关联，尚未引入持久 launch ID。
- CI 中真正的 Linux/macOS 桌面构建矩阵；当前只有服务端桥接的 Ubuntu 构建。
- 非任务型 CLI 命令（`auth login/refresh`、`pack inspect`、`server status/sync`、`doctor`）不注册 `CancelToken`，依赖操作系统默认信号终止；`launch`/`loader install` 在注册前的 Java 探测也可能延迟取消观察。Windows 进程级信号测试已覆盖；Unix SIGTERM 的真实进程路径尚未在 Windows 开发机上执行。
- CLI 尚未暴露 Minecraft 版本目录、加载器目录、本地模组管理或 Modrinth 安装命令；桌面端与 CLI 仍共享 core，但不是每个新 UI 流程都有 CLI 入口。
- 发布流程已加入 tag 祖先校验、受保护 Environment、updater 签名验证和 `requireSignedVersion`；仍未配置 Authenticode，且未在有真实签名密钥的本地环境完成一次 signed release 演练。

## 17. 主要证据索引

- 任务运行时：`crates/launcher-core/src/task.rs`
- 计划执行器：`crates/launcher-core/src/plan.rs`
- 统一下载器：`crates/launcher-core/src/download.rs`
- Minecraft 版本目录：`crates/launcher-core/src/version_catalog.rs`
- 加载器版本目录：`crates/launcher-core/src/loader_catalog.rs`
- 本地模组扫描：`crates/launcher-core/src/mods.rs`
- Modrinth 客户端、依赖计划与安装：`crates/launcher-core/src/modrinth.rs`
- 事务与恢复：`crates/launcher-core/src/transaction.rs`
- 实例 manifest：`crates/launcher-core/src/instance.rs`
- 文件所有权：`crates/launcher-core/src/ownership.rs`
- 完整性缓存：`crates/launcher-core/src/integrity.rs`
- 服务器同步：`crates/launcher-core/src/server_sync.rs`
- 包处理：`crates/launcher-core/src/packs.rs`
- 加载器：`crates/launcher-core/src/loader.rs`
- Java：`crates/launcher-core/src/java.rs`、`java_install.rs`
- 启动：`crates/launcher-core/src/launch.rs`、`version.rs`
- Tauri 任务桥接：`src-tauri/src/tasks.rs`
- Tauri 版本/模组/Modrinth 命令：`src-tauri/src/library.rs`
- Tauri 命令/事件：`src-tauri/src/commands.rs`
- 实例索引：`src-tauri/src/instances.rs`
- 前端事件 API：`src/api.ts`
- 前端状态：`src/hooks/useLauncherState.ts`
- 共享协议：`crates/mossbridge-protocol/src/lib.rs`
- 服务端 CLI：`tools/server-cli/`
- 客户端 CLI：`tools/launcher-cli/`
- CLI 取消控制：`tools/launcher-cli/src/cancel_control.rs`
- CI：`.github/workflows/ci.yml`
