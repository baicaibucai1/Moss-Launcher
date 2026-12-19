# Moss 启动器 Spike 计划

- 状态：进行中
- 目标：在正式实现前验证最高风险的技术假设
- 时间盒：1～2 周（按可投入时间调整）
- 关联文档：[架构与 V1 范围](architecture.md)

## 当前进度

- S1 原版启动：已完成（2026-12-08）
  - 目标：Minecraft 1.21.1 + Temurin JRE 21
  - 已验证：干净目录安装、窗口标题 `Minecraft 1.21.1`、资源加载、声音与渲染初始化、正常退出码 0
  - CLI 启动命令：`target\debug\launcher-cli.exe launch --version 1.21.1 --root .minecraft-test --username Dev --memory 2048`
  - 质量门：`cargo fmt`、`cargo clippy --workspace --all-targets --offline -- -D warnings`、`cargo test --workspace --offline`
  - 已修复：相对游戏目录与 Java 工作目录叠加导致的嵌套目录问题
- S0 Tauri 构建链：已完成（2026-12-08）
  - Tauri 2 + React 19 + Vite 8 可构建、启动并生成 NSIS 安装包
  - NSIS 安装包实测约 5.0 MiB，安装到当前用户并可启动
  - Tauri command 已向页面返回 Java、数据目录和版本状态
- S2 Java 检测与自动安装：已完成（2026-12-09）
  - 支持 `MOSSBRIDGE_JAVA`（兼容 `MC_LAUNCHER_JAVA`）、受管运行时、`JAVA_HOME`、Windows 注册表、常见安装目录、`PATH` 和开发 `.tools`
  - 受管运行时位于游戏目录之外；解析 `java -version`，只接受 Java 21+，探测带超时和输出上限
  - UI 缺少 Java 时禁用启动并提供“安装 Java 21”入口；下载进度通过独立的 `launcher://java-install` 事件回传
  - 自动安装使用 Adoptium Temurin JRE 21 Windows x64：API 元数据、优先清华镜像、官方 Release 回退、SHA-256/大小校验、安全 ZIP 解压和安装后 `java -version` 复验
  - 已用真实网络下载验证：Temurin `21.0.13.1+2-LTS`；安装命令为 `target\debug\launcher-cli.exe java install --root <dir>`
  - 边界：自动安装仅支持 Windows x64；网络受限时仍可通过 `MOSSBRIDGE_JAVA` / `JAVA_HOME` 指定 Java
- S3 包体识别与导入：完成识别矩阵（2026-12-09）
  - Modrinth `.mrpack`：读取 ZIP 中央目录与 `modrinth.index.json`，还原名称、版本、Minecraft、加载器、文件、下载源和 overrides
  - CurseForge：校验 `manifest.json` 的 `manifestType` / `manifestVersion` / `minecraft.version` / primary 加载器，输出 `projectID/fileID` 引用与 overrides
  - MultiMC / Prism：读取 `mmc-pack.json` 与 `instance.cfg`，解析 `net.minecraft` 和加载器组件，识别 `minecraft/` 或 `.minecraft/` 游戏根
  - 完整实例 ZIP：支持无包装、单层目录包装、`.minecraft/`、`minecraft/`；从 `versions/<id>/<id>.json` 推断版本和常见加载器，失败时写入 `missing`
  - 已校验路径穿越、大小写冲突/重复路径、符号链接、Windows 保留设备名、无效下载协议、重复 CurseForge project/file、多个游戏根和服务端目录
  - 识别阶段不解压、不执行包内文件；安装阶段支持 Modrinth、CurseForge 和元数据完整的完整实例 ZIP
  - CurseForge 通过官方批量 API 解析文件，要求个人 API key；安装前校验 projectID/fileID、文件名、大小、SHA-1 与下载 URL
  - 完整实例 ZIP 会跳过运行库、资源、日志、存档、个人设置和账号文件；缺少 Minecraft 版本或 mods 无法识别加载器时阻止安装
  - 安装写入使用事务日志，覆盖先备份、失败逆序恢复；启动安装任务时自动恢复中断事务
  - 服务端 CLI `pack` 可从客户端目录生成带 `overrides/.mossbridge/server.json` 的 `.mrpack`；客户端识别后自动填入服务器地址，安装时排除该元数据目录
  - 从服务端整合包目录下载时使用目录响应的 `server` 字段作为回退，已在真实服务器上验证 Bearer 鉴权、下载和 SHA-256
  - CLI：`target\debug\launcher-cli.exe pack inspect <file.mrpack|zip>`
  - CLI 安装：`target\debug\launcher-cli.exe pack install <file.mrpack|zip> --root <dir>`
  - 导出：`target\debug\launcher-cli.exe pack export --root <game-dir> --output <file.mrpack>`
- S5 Forge/NeoForge/Fabric/Quilt：完成基础加载器链路（2026-12-09）
  - 使用官方 NeoForge installer 的 headless `--installClient` 流程，不复制或自行重写 processors
  - 下载 `neoforge-{version}-installer.jar`，同时下载并校验 `.sha256`；installer 缓存在 `<root>/downloads/loaders/neoforge/<version>/`
  - 自动生成最小 `launcher_profiles.json`，installer 日志写入 `<root>/logs/loaders/neoforge-<version>-install.log`
  - `prepare_local_version` 支持 `inheritsFrom` 合并、父/子 libraries 覆盖和 `arguments.jvm/game` 追加；生成加载器同名版本 jar，满足 NeoForge `-DignoreList` 约束
  - 真实启动验证成功：NeoForge `21.1.268` 加载、Minecraft `1.21.1` 进入资源初始化、进程正常退出；classpath 107 项
  - 启动参数已确认包含 `--quickPlayMultiplayer`，连接地址来自当前实例；服务器可设置 `autoJoin: false` 关闭直连
  - Forge 已用 `1.21.1` + `52.1.20` 官方 installer 实测安装；版本 JSON 中空下载 URL 的 client artifact 会校验本地文件后复用
  - Fabric `0.16.14` 与 Quilt `0.30.2` 已实测安装，分别生成 `fabric-loader-0.16.14-1.21.1` 与 `quilt-loader-0.30.2-1.21.1`
  - 加载器版本目录和 `launcher_profiles.json` 使用事务备份；保留式备份让 installer 原地修改 profile，失败时恢复原文件
  - 已知边界：installer 下载的共享 libraries 在失败后保留为缓存；代理认证参数尚未传递给 Java installer
- S4 微软登录：实现完成，等待 Azure 应用 client ID 联调（2026-12-09）
  - 设备码 OAuth、Xbox Live、XSTS（RETAIL）、Minecraft Services 登录、entitlements 与 profile 链路已实现
  - refresh token 与公开档案保存到 Windows Credential Manager；access token 不落盘，调试输出脱敏
  - UI 已接入设备码提示、账户卡片、退出登录；启动时自动刷新，并在 `LaunchConfig` 中注入 `msa` 身份参数
  - 真实联调需要自有 Azure 应用 client ID，并确认应用获准调用 Minecraft API；配置与验证见 [microsoft-auth.md](microsoft-auth.md)
- S6 Tauri 薄壳：进行中（2026-12-08）
  - 首页、设置、运行记录、准备与启动按钮已接入
  - `launcher://stage`、`launcher://exited` 与 `launcher://java-install` 事件已接通
  - 已生成 Windows NSIS 安装包
  - 尚未使用 `tauri-specta` 生成类型，当前手写 TypeScript 契约
- S7 自动更新：完成基础配置（2026-12-10）
  - 接入 Tauri updater 与 process 插件，启动后自动检查，设置页可手动检查并安装
  - 更新端点指向 GitHub Releases 的 `latest.json`，安装包使用 minisign 签名；公钥写配置，私钥只保留在发布机
  - NSIS 构建已生成 `Mossbridge_0.1.3_x64-setup.exe` 与 `.sig`
- S8 私服托管账户与登录桥接：完成基础实现（2026-12-10）
  - 服务端 CLI 支持 `offline`、`managed`、`mixed`，提供登记、换绑、改名、皮肤和登录校验 API
  - 客户端保存设备令牌到 Credential Manager；账户中心支持创建、换绑、改名、皮肤上传和预览
  - NeoForge 1.21.1 桥接源码可构建为 `mossbridge_bridge-1.0.0.jar`，通过设备证明和 CLI 返回的稳定 UUID 替换离线 GameProfile
  - 登录证明使用域分离哈希和 UUID v8 标记；`managed` 模式强制要求 CLI 访问密钥
  - 尚未完成真实 NeoForge 服务端登录联调；桥接只覆盖离线模式 1.21.1，皮肤只在启动器预览
- 已知边界：
  - 微软登录代码已完成，但尚缺 Azure client ID 的真实账号验证
  - 重复启动仍会重新遍历 assets 做校验，S1 阶段接受该开销
  - 当前桌面端已支持独立实例目录；版本、运行库和资源文件仍共用
  - 安装版不会打包完整 JRE，首次使用按需下载到共享 Java 目录
  - NeoForge 登录桥接已编译，但登录阶段 Mixin 尚未在真实服务端完成端到端验证
- 下一步：联调 S4 微软登录和 S8 NeoForge 登录桥接；其余计划项（CurseForge、完整 ZIP、Forge/Fabric/Quilt、导出、安装回滚、整合包内置服务器地址和自动更新）已完成

## 1. 为什么先做 Spike

这套架构最大的风险不是 UI，而是下面四件事：

1. Rust 能否稳定完成 Java 进程、Windows API、文件事务和异步下载。
2. Tauri 2 + Rust Core + React 的 IPC、事件和构建链是否顺畅。
3. 包体识别能否覆盖真实的标准包和完全 zip。
4. Forge/NeoForge installer 能否被受控调用并生成可启动的实例。

Spike 只回答这些问题，不追求完整 UI，也不追求所有包格式。

## 2. Spike 交付物

建议先建立最小工作区：

```text
src/                          # React + Vite 最小页面
src-tauri/
  Cargo.toml                  # workspace
  src/                        # Tauri commands
  crates/
    launcher-core/
    launcher-windows/
tools/
  launcher-cli/
tests/fixtures/packs/
```

CLI 先提供这些命令：

```text
launcher-cli java list
launcher-cli version install vanilla <version>
launcher-cli launch --instance <path>
launcher-cli pack inspect <zip>
launcher-cli pack install <zip> --target <path>
launcher-cli auth login
```

## 3. Spike 任务

### S0. 工作区与构建链

- Tauri 2 + React + TypeScript 能启动空白窗口。
- Rust workspace 能同时构建 `launcher-core`、`launcher-windows`、`launcher-cli`。
- `cargo fmt`、`cargo clippy`、`cargo test` 可运行。
- `pnpm lint`、`pnpm test`、`pnpm tauri build` 可运行。
- 生成一个 Windows 安装包或 portable 包。

退出条件：命令行一条命令能构建，Tauri 窗口能打开。

### S1. 原版启动

- 以 **Minecraft 1.21.1 + Java 21** 为首个目标。
- 解析 Mojang version manifest。
- 下载 client jar、libraries、assets、natives。
- 生成 classpath、JVM 参数、游戏参数。
- 在 CLI 中启动一个原版实例。
- 捕获 stdout/stderr，游戏能进入主菜单。

退出条件：干净目录中，从零安装并启动 1.21.1。

### S2. Java 检测

- 检测 `MOSSBRIDGE_JAVA`、受管运行时、`JAVA_HOME`、注册表、常见安装路径和 `PATH`。
- 执行 `java -version`，解析主版本。
- 根据 Minecraft 版本选择 Java 8/17/21。
- 没有合适 Java 时给出明确错误，并支持 Windows x64 一键安装 Temurin JRE 21。
- 下载必须校验大小和 SHA-256，解压要拒绝路径穿越和符号链接。

退出条件：在未安装 Java 的机器上，能正确报错或完成自动安装并再次通过检测。

### S3. 包体识别

准备真实样本：

- 一个 CurseForge `manifest.json` 包
- 一个 Modrinth `.mrpack`
- 一个完全实例 zip
- 一个损坏 zip（路径穿越或缺失 manifest）

实现：

- 只读 zip 中央目录
- 剥掉单一顶层目录
- 识别格式、游戏版本、加载器
- 输出 `PackDescriptor` JSON
- 置信度不足时返回 `missing`，不猜

退出条件：四个样本都能得到预期结果，损坏样本被拒绝。

### S4. 微软登录

- 自有 Azure 应用注册。
- 设备码流程获取 Microsoft token。
- 完成 Xbox Live → XSTS → Minecraft Services 链路。
- 获取 Minecraft profile（UUID、name）。
- 刷新 token，令牌存系统凭据库。
- 日志不出现 token。

退出条件：CLI 登录后能拿到有效 profile，重启后能刷新。

实现状态（2026-12-09）：代码链路已完成，CLI 提供 `auth login/status/refresh/logout`，安装版 UI 可发起设备码登录。真实退出条件尚未验证，因为仓库不内置 Azure client ID，也不借用第三方启动器的应用身份。

### S5. Forge/NeoForge

只针对服务器实际使用的精确版本：

- 下载 installer。
- 在临时目录运行 installer。
- 解析 `install_profile.json` 和生成的 version JSON。
- 处理 processors（如果 installer 未完成）。
- 校验输出文件。
- 生成 `LaunchPlan` 并启动。

退出条件：指定版本能安装、启动、进入主菜单。

如果这一项在时间盒内无法稳定，记录具体阻塞点，不要用“再试几天”掩盖风险。

当前实现状态（2026-12-09）：NeoForge `21.1.268`、Forge `52.1.20`、Fabric `0.16.14` 和 Quilt `0.30.2` 均已用 Minecraft `1.21.1` 实测安装并通过 `launch --dry-run`。Forge/NeoForge 使用官方 installer headless 流程；Fabric/Quilt 使用官方 meta profile。版本目录、`launcher_profiles.json` 写入已纳入事务回滚；共享 libraries 作为缓存保留。

### S6. Tauri 薄壳

- 首页显示 Java 状态、实例状态、启动按钮。
- Tauri command 调用 Core，事件回传进度。
- 使用 `tauri-specta` 生成 TypeScript 类型。
- 前端不直接访问文件系统或启动进程。

退出条件：点击按钮能触发 CLI 已验证的启动流程，进度可见。

## 4. 退出标准

Spike 通过的最低标准：

- S0、S1、S2、S3、S4 全部通过。
- S5 至少跑通服务器实际使用的加载器。
- 关键路径没有把逻辑写进 Tauri command。
- 没有复制 HMCL 代码或资源。
- 形成一份“继续 / 调整 / 回退”的结论。

## 5. 回退条件

如果出现以下情况，暂停正式实现并重新评估：

- Rust 在进程树、异步下载、Windows API 上反复卡住，时间盒内无法稳定。
- Tauri 2 的 IPC/事件/打包在目标 Windows 环境不可接受。
- Forge/NeoForge 安装无法在受控流程中稳定完成。
- 包体识别需要大量格式特判，说明 V1 范围过大。

回退不等于推翻产品：

- 包格式、`PackDescriptor`、`InstallPlan`、`LaunchPlan` 可以保留。
- 可切换到 C#/WPF，或缩小 V1 加载器范围。

## 6. 不在 Spike 内

- 完整 UI 设计
- 多实例管理
- 安卓
- 模组市场
- 全套错误提示
- 性能优化

## 7. Spike 结束后的动作

1. 记录每个任务的结论、耗时、阻塞点。
2. 更新 `docs/architecture.md` 的决策记录。
3. 决定是否进入 V1 实现。
4. 如果继续，按 M1～M5 建立第一批 issue。
