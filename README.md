# Mossbridge

面向 Windows 的 Minecraft Java 版启动器，常规启动器能力与服务器接入/CLI 能力并行发展。

## 当前状态

- 阶段：S1 原版启动、S2 Java 检测与自动安装、S3 包体识别与导入、S5 四类加载器运行时已完成；S4 微软登录已实现，等待 Azure client ID 做真实联调，Tauri 2 安装版 UI 已可运行
- 平台：Windows 10/11 x64（V1）
- 技术路线：Tauri 2 + Rust Core + React/TypeScript
- 首个启动目标：Minecraft 1.21.1（Java 21）
- 产品性质：非盈利、朋友私服使用
- 当前能力：官方 Minecraft 版本目录及缓存、正式版/历史/快照筛选、五种游戏环境创建、稳定 loader 推荐、多实例已安装状态、断后手动重试、按目标 Java 版本检测和便携安装、Mojang 资产与库校验复用、本地模组管理和 Modrinth 依赖事务安装；服务器账户、服务发现、整合包和同步 CLI 仍为可选能力。Forge/NeoForge 依赖目标 loader 官方 Java 兼容性。
- 当前源码版本为 **0.1.4**，本地构建与[公开发行版](https://github.com/baicaibucai1/Mossbridge/releases/latest)可能不同。
- 最后更新于 2026-12-14

## 0.1.4 游玩测试

1. 打开「实例列表 → 新建实例 → 下载游戏」，选择 Minecraft 1.21.1 和原版，留空服务器地址。首次下载需要联网，按提示选择或安装 Java 21。
2. 启动游戏，创建一个临时单人世界，保存退出。重新打开同一实例，确认世界和设置仍在。
3. 另建一个 Fabric 实例，在模组管理中从 Modrinth 安装兼容的模组，检查依赖后启动。使用新世界测试，避免用不同加载器打开已有存档。

这一版按目标版本匹配 Java，支持在原实例重试安装。启动器会把空白或结构损坏的版本清单、长度与声明不符的客户端 JAR 标为需要修复。实例列表只做轻量检查，无法识别所有同长度的文件损坏。诊断预览现在保留 `26.1` 等新版版本号，尚未接入服务器上传。

如遇失败，请记录实例名称、游戏与加载器版本、Java 主版本和失败步骤。先查看活动页的任务结果，进入游戏后再崩溃可查看实例目录的 `logs/latest.log` 和 `crash-reports/`。分享前请删去令牌、私服地址、聊天记录和个人路径。

## 产品原则

启动器优先服务私人服务器和朋友群体，但通用启动器基础必须保持可用：Java、原版版本、加载器、实例、整合包和启动流程不能因服务器功能而被削减。服务器同步、账户、协议和 CLI 是主要差异化方向，并应复用同一套核心安装、下载、完整性和任务基础设施。

## 常规游戏创建

在「实例列表 → 新建实例 → 下载游戏」中，先选 Minecraft 版本，再从卡片总览选择加载器。默认安装原版。点 Forge、NeoForge 或 Fabric 会选中该加载器并列出兼容版本，点具体版本返回总览。一次只能使用一种加载器，点击「恢复原版」可取消选择。Java、隔离模式和服务器各自有独立卡片。实例名留空时会跟随所选版本自动生成。

NeoForge 按 Minecraft 的具体版本筛选。例如 `1.21.1` 对应 `21.1.x`，`26.1` 对应 `26.1.0.x`，`26.1.1` 对应 `26.1.1.x`。如果目录中只有测试版，选择页会明确提示。切换游戏版本会重新选择兼容的加载器版本。

在「设置 → 下载设置 → Minecraft 下载源」选择下载方式。选择会保存在本机，重新打开「新建实例」后可看到清单来源。点击「刷新」可重新联网获取。请求失败时有缓存就显示缓存提示，没有缓存则显示错误并等待手动重试。

| 选项 | 下载顺序 |
| --- | --- |
| 自动选择（默认） | 优先 Mojang，清单请求失败后尝试 BMCLAPI，优先沿用可用来源 |
| 国内镜像优先 | 先请求 BMCLAPI，失败后尝试 Mojang |
| 仅使用官方源 | 不使用 BMCLAPI，适合希望只信任官方版本清单的用户 |

策略覆盖 Minecraft 版本清单、版本元数据、客户端、官方运行库和资源文件。BMCLAPI 是第三方镜像。下载文件仍按清单和元数据中的摘要校验。资源或运行库切换来源成功后，同类文件优先使用成功的来源。加载器目录与安装器、Java、Modrinth、私服和账户请求各自独立。

从「实例列表 → 新建实例 → 下载游戏」选择版本和加载器。默认显示正式版，可搜索 Mojang 官方版本、切换「快照与 Beta / Alpha」或显示全部历史版本；本地版本标记为「已安装」。新实例名称可留空并自动按 Minecraft 版本及加载器命名。服务器地址可留空；自动加入是独立选项，不会因填写地址而自动勾选。加载器从官方目录按 Minecraft 版本筛选，优先推荐稳定版；无兼容版本和目录错误会显示原因，换游戏版本后重新查询。Java 需求从版本元数据读取。若本地缺少适合 Java，会提示下载 Temurin；Forge/NeoForge 也可以先安装游戏，再补 Java 并在实例页点「安装 / 修复」。创建窗口和任务页会显示阶段、进度和实时下载速度。下载资源时可以修改实例名并点击「保存名称」。取消后保留已校验的文件，可在原实例上点「安装 / 修复」继续。已安装的 Modrinth 搜索、依赖解析和事务安装仍可从实例页按版本与加载器自行管理，不强制捆绑额外模组。

基础创建默认使用 4 GiB 标准隔离，沿用原有完整隔离选项。已有实例的重命名、复制、删除和整合包待安装回收策略保持不变；默认实例和用户数据不会因安装失败自动删除。Java 按客户端主版本与实例加载器 profile 选择。便携 Temurin 安装器支持 Windows x64；非 Windows 用户必须自行配置合适的 Java。尚未在本轮验证 snapshot、各个历史 Alpha/Beta、大量内存配置或长时间断网重试。

本轮真实安装验证在 `.tmp/minecraft-smoke` 隔离目录完成：Minecraft 1.21.1 Vanilla、Fabric 0.20.1、Quilt 0.24.0、NeoForge 21.1.268 安装成功，Temurin Java 21 安装成功。Forge 52.1.20 已从官方目录选出，但其 Maven 安装器 SHA-256 endpoint 超时；现有安全策略拒绝退回 SHA-1，故 Forge 安装未完成。没有启动游戏，也没有更改原有游戏数据。浏览器预览不代表 Tauri 桌面运行时的全路径端到端安装测试。

## 文档

- [Mossbridge 架构与 V1 范围](docs/architecture.md)
- [V2 服务发现、准入与发布计划（含本地联调和实现进度）](docs/protocol/README.md)
- [朋友联机与中继成本（讨论稿）](docs/friends-p2p.md)
- [客户端同步协议](docs/server-sync.md)
- [微软登录](docs/microsoft-auth.md)
- [服务器账户与皮肤](docs/accounts.md)
- [发布与签名](docs/release.md)
- [NeoForge 登录桥接](server-bridge/README.md)
- [Spike 计划](docs/spike-plan.md)
- [应用图标](app-icon.svg)
- [界面标志](src/assets/mark.svg) · [Mossbridge 字标](src/assets/wordmark.svg)

## 首页与实例封面

点击左上角 Mossbridge 返回首页。点击实例名打开快速切换菜单，或用封面两侧的箭头切换实例。点击头像组或在线人数可查看游戏服务器公开的玩家名单，服务器可能只返回部分名字。CLI 提供公开皮肤时，首页最多显示三个头像。点击延迟或版本栏可查看服务器简介、运行环境和进程。下载图标打开任务与日志，右上角头像打开账户。

点击延迟旁的铅笔或「实例列表 → 编辑首页」选择首页来源。设置按实例 ID 存在本机 WebView 的 IndexedDB 中，不上传到服务器，不随整合包导出。启动时仍显示过桥动画。

- **跟随服务器**。新实例默认使用此模式。桌面端从已绑定的 CLI 或与当前游戏地址匹配的清单来源读取公开的 `GET /v1/home`，不带账户凭据，不跟随重定向。停留在首页时每 5 分钟刷新，也可以点击刷新按钮。服务器没有提供网页、超时或内容无效时，回退到明信片。
- **自定义网页**。直接修改 HTML 或导入单个 `.html` 文件，预览后保存。此模式不请求服务器首页。
- **明信片**。旧版已保存的封面保持此模式。选择内置场景、浮岛线稿或不超过 10 MB 的本地 JPG、PNG 或 WebP 图片。点击图片可以切换题字，清空标题和寄语后保存可只显示图片。也可在选好备用封面后切回「跟随服务器」再保存。

服主可以将 [松林小报示例](docs/home.html) 复制到 `mossbridge-server serve` 的发布目录，与 `manifest.json` 同级，文件名为 `home.html`。CLI 每次请求读取该文件，修改后无需重启。这个接口公开访问，请勿写入私密信息。使用反向代理时也需转发 `/v1/home`。

两种网页均使用沙箱，支持 UTF-8 单文件 HTML（最多 1 MiB、5000 个元素）、内联 CSS、Base64 内嵌的 PNG、JPEG、WebP、GIF 图片和 `<details>` 折叠内容。脚本、表单、外部资源、页面跳转及嵌套网页均禁用。浏览器预览的松林实例使用本地示例，其他两个实例演示明信片回退。

## 安装版

```powershell
Start-Process 'target\release\bundle\nsis\Mossbridge_0.1.4_x64-setup.exe'
```

默认安装到当前用户目录 `%LOCALAPPDATA%\Mossbridge`。游戏数据位于 `%APPDATA%\Mossbridge\minecraft`，日志位于 `%LOCALAPPDATA%\com.mossbridge.launcher\logs`。

多实例数据布局：

- `%APPDATA%\Mossbridge\minecraft`：默认实例的游戏目录，同时保存共享的 `versions`、`libraries`、`assets`。
- `%APPDATA%\Mossbridge\instances\<instance-id>`：新建实例的游戏目录；Modded 实例共享运行时缓存，Full 实例还会在此保存独立的 `.runtime`，Shared 实例只保存元数据并使用共享游戏根。
- `%APPDATA%\Mossbridge\instances.json`：稳定实例 ID、显示名、目录和当前实例的索引。
- `%APPDATA%\Mossbridge\instances\<instance-id>\.mossbridge\instance.json`：每实例 manifest，保存版本、加载器、服务器、隔离、Java/内存/参数和所有者修订；索引与 manifest 同时存在时以 manifest 为运行期设置权威来源。
- `%APPDATA%\Mossbridge\java\runtime\temurin-<主版本>` 保存启动器管理的 Java，各主版本独立存放在游戏目录之外。

顶部「实例列表」是本地游戏环境的统一入口。新建实例提供「下载游戏 / 导入整合包 / 从服务器获取」三种来源：下载游戏使用真实 Mojang 版本目录和动态加载器版本；导入整合包可扫描服务端 CLI 的 `.mrpack` 目录，也可直接拖入本地 `.mrpack` / `.zip`；从服务器获取复用现有 Mossbridge Server CLI 目录、密钥、校验和安装流程。普通实例可以不填服务器地址并直接启动到单人游戏主界面；服务器地址和自动加入分别管理。每个实例可以打开独立的模组管理，扫描 `mods/` 元数据、启用/禁用、添加本地 JAR，并通过 Modrinth 搜索、解析依赖和事务安装。Modrinth、CurseForge 和元数据完整的完整实例 ZIP 会创建独立实例并安装客户端文件，MultiMC/Prism 当前只做识别与展示。实例可以重命名、复制、删除和导出可重新导入的 `.mrpack`，默认不含存档和个人设置。空闲时关闭主窗口会隐藏到系统托盘。下载时可确认取消任务并等待清理后退出。游戏运行时，关闭窗口或从托盘选择退出会隐藏启动器，游戏继续运行。

首次以 Mossbridge 启动时，如果新数据目录不存在且旧目录 `%APPDATA%\MCLauncher\minecraft` 存在，启动器会优先把整个旧父目录 `%APPDATA%\MCLauncher` 迁移到 `%APPDATA%\Mossbridge`，同时带上 `instances.json`、`instances/`、受管 Java、`server-accounts.json` 和 `launch-session.json`。如果目标父目录已经存在，则只迁移尚不存在的游戏目录和状态条目，不覆盖新目录中的文件；默认游戏目录迁移失败时继续使用旧目录，保证已有客户端仍可启动。

实例记录会保存 Minecraft 版本和加载器。当前默认实例使用 Minecraft `1.21.1` + NeoForge `21.1.268`；通过新建向导下载游戏时会立即安装所选版本和加载器，从整合包或服务端同步清单读到版本信息后也会更新实例记录。加载器安装按实例选择 NeoForge、Forge、Fabric 或 Quilt：NeoForge/Forge 调用官方 installer 的 headless `--installClient` 流程，并强制校验安装器 SHA-256；缺少 SHA-256 时 fail-closed，不降级到 SHA-1。Fabric/Quilt 使用官方 meta profile；日志写入游戏目录下的 `logs/loaders/`。加载器安装和整合包写入使用事务日志，失败会恢复旧版本目录和 `launcher_profiles.json`；安装期间会阻止重复启动任务。

启动器按游戏和加载器所需的 Java 主版本查找运行时。候选来源包括 `MOSSBRIDGE_JAVA`（兼容 `MC_LAUNCHER_JAVA`）、受管运行时、`JAVA_HOME`、Windows 注册表与常见安装目录、`PATH`。Windows x64 用户可按提示安装对应的 Eclipse Temurin JRE。安装前校验 Adoptium 提供的 SHA-256 与文件大小，安装后执行 `java -version` 复验。

## 开发与构建

只调整界面时优先使用浏览器预览，不必反复启动或编译 Tauri：

```powershell
pnpm dev
```

打开 <http://127.0.0.1:1420/>。浏览器预览提供三个示例实例，可以切换封面和演示过桥动画，不探测本机 Java，也不会启动游戏。预览的封面设置与桌面版独立。修改 `src/` 后会即时热更新。执行 `pnpm build` 和 `pnpm tauri build --no-bundle` 可验证前端和桌面可执行文件，生成安装包时参见[发布与签名](docs/release.md)。

```powershell
pnpm install
pnpm tauri dev
pnpm tauri build
```

如果 Tauri 下载 NSIS 超时，但本机已有 NSIS 缓存，可先设置：

```powershell
$env:NSIS_PATH = "$env:LOCALAPPDATA\tauri\NSIS"
pnpm tauri build
```

CLI 仍可用于独立验证 Core：

```powershell
cargo build --workspace --offline
target\debug\launcher-cli.exe doctor
target\debug\launcher-cli.exe auth status
target\debug\launcher-cli.exe auth login
target\debug\launcher-cli.exe java install --root .minecraft-test
target\debug\launcher-cli.exe java install --root .minecraft-test --json
target\debug\launcher-cli.exe launch --version 1.21.1 --root .minecraft-test --username Dev --memory 2048 --server play.example.com:25565
target\debug\launcher-cli.exe pack inspect <file.mrpack|zip>
target\debug\launcher-cli.exe server sync mc.example.com:35383 --root .minecraft-test
target\debug\launcher-cli.exe server update mc.example.com:35383 --root .minecraft-test
target\debug\launcher-cli.exe server update mc.example.com:35383 --root .minecraft-test --json
```

根 CI 位于 `.github/workflows/ci.yml`，固定 Rust `1.94.0`、Node.js `22.12.0` 和 pnpm `11.25.0`。本地可离线执行的核心检查为：

```powershell
cargo fmt --all -- --check
cargo test --workspace --offline
cargo clippy --workspace --all-targets --offline -- -D warnings
pnpm install --frozen-lockfile --offline
pnpm build
```

联网时可执行只读 Modrinth 联调（搜索 + 具体版本依赖计划，不写入游戏目录）：

```powershell
cargo run -p launcher-core --example modrinth_smoke
```

Windows runner 需要 MSVC v143、Windows SDK 和 WebView2；完整 CI 还需要联网安装依赖。签名密钥只存放在受保护的 GitHub Environment `release` 中，不写入仓库；普通 push、PR 和不带 tag 的 `workflow_dispatch` 不读取密钥、不发布。不带 tag 的手动触发只构建未签名的 Windows 安装包与 CLI 并上传 Actions artifact，不能用于自动更新。发布所需 secrets、Environment 审批和完整流程见 [发布与签名](docs/release.md)。

服务端 CLI 位于 [`tools/server-cli`](tools/server-cli/README.md)，是项目的正式 Rust 组件。它生成内容寻址清单、校验客户端文件并提供只读 HTTP 服务；Linux 发布产物是静态 musl 单文件，不需要 Python 或其他运行时。运行测试：

```powershell
cargo test -p mossbridge-protocol -p mossbridge-server-core -p mossbridge-server
```

构建服务端二进制：

```powershell
cargo build -p mossbridge-server --release
```

Linux 静态发布：

```bash
rustup target add x86_64-unknown-linux-musl
RUSTFLAGS="-C linker=$(rustc --print sysroot)/lib/rustlib/x86_64-unknown-linux-gnu/bin/rust-lld -C link-self-contained=yes" \
cargo build -p mossbridge-server --release --target x86_64-unknown-linux-musl
```

产物位于 `target/x86_64-unknown-linux-musl/release/mossbridge-server`，可直接复制到相同架构的 Linux 服务器。若系统已安装 `musl-gcc`，也可以把 linker 换成 `musl-gcc`。

发布服务默认使用 Minecraft 游戏端口的下一个端口，例如游戏端口 `35383` 对应清单端口 `35384`。公网长期部署仍应在前面增加 HTTPS 反向代理。

首次启动会下载版本 JSON、client jar、libraries、assets 和 natives。未登录微软账户时使用离线用户名；登录后启动器会在每次启动前刷新微软令牌并使用正版档案。

点击右上角头像管理服务器账户。服务端 CLI 的 `offline`、`managed`、`mixed` 模式都可以登记账户，`managed` 必须配置访问密钥。创建时会显示一次 6 位换绑码，设备令牌保存在 Windows 凭据管理器。托管账户支持改名、换绑和 PNG 皮肤上传，`mixed` 模式仍允许游客按原名进入。稳定 UUID 需要部署 [`server-bridge`](server-bridge/README.md)，否则原版离线服务端仍会按游戏名计算 UUID。原版客户端不接受未签名的服务器皮肤，因此皮肤目前只在启动器中预览。详见 [服务器账户与皮肤](docs/accounts.md)。

微软登录需要自有 Azure 应用 client ID。可在账户页填写 Azure 应用 ID，也可设置 `MOSSBRIDGE_MS_CLIENT_ID` 或在构建时提供同名环境变量。登录只把 refresh token 与公开档案写入 Windows Credential Manager，access token 仅存在内存中。Minecraft Services 对新 Azure 应用有独立准入要求，具体配置与验证方法见 [微软登录](docs/microsoft-auth.md)。

服务器默认在启动 1.21.1 时使用 Minecraft 的 `--quickPlayMultiplayer` 参数直接连接，不进入单人游戏主界面。服务端可通过清单或整合包元数据设置 `autoJoin: false`，让客户端只启动到主界面。

设置中的“游戏偏好”统一管理 Minecraft 显示语言、鼠标灵敏度和主音量，默认值分别为简体中文、50% 和 100%。这些偏好对所有实例一致；启动前会以事务方式更新当前实例 `options.txt` 的 `lang:`、`mouseSensitivity:` 和 `soundCategory_master:`，保留画面、按键等其他游戏设置。

整合包识别支持四类包体：

- Modrinth `.mrpack`：读取 `modrinth.index.json`，解析 Minecraft/加载器版本、文件哈希、下载源、`env` 标记与 `overrides`。
- CurseForge：校验 `manifestType = minecraftModpack`、`manifestVersion = 1`、`minecraft.version` 与 primary 加载器，输出 `projectID/fileID` 引用和 `overrides` 计数；安装时通过官方批量 API 解析文件，校验文件身份、大小、SHA-1 和下载地址。
- MultiMC / Prism：读取根级 `mmc-pack.json` 与 `instance.cfg`，解析 `net.minecraft` 和加载器组件；当前只识别。
- 完整实例 ZIP：剥离单层目录或 `.minecraft` / `minecraft` 根，识别 `mods/`、`config/`、`versions/`、`libraries/`、`assets/` 等布局；能从 `versions/<id>/<id>.json` 推断版本和常见加载器，推断失败时写入 `missing` 并降低置信度。

识别阶段不会解压或执行包内文件；安装阶段会下载 client/both 文件并解压 overrides 或完整实例 ZIP 中的客户端文件，绝不执行包内程序。完整实例 ZIP 会跳过 `versions/`、`libraries/`、`assets/`、`logs/`、存档、`options.txt`、`servers.dat` 和启动器账号文件；未声明 Minecraft 版本，或包含 `mods/` 但无法识别加载器时会阻止安装。所有格式都会拒绝路径穿越、重复/大小写冲突路径、符号链接、Windows 保留设备名和明显的服务端目录。

CurseForge 安装需要个人 API key。可以在“设置 → 整合包下载”中保存到 Windows 凭据管理器，也可以设置 `MOSSBRIDGE_CURSEFORGE_API_KEY`；项目不内置任何第三方 key。

服务端 CLI 的 `pack` 命令可以把客户端目录打成带服务器元数据的 `.mrpack`。元数据位于 `overrides/.mossbridge/server.json`，客户端识别后会直接填入服务器地址；从服务端整合包目录下载时，也会使用目录响应中的 `server` 字段作为回退。`.mossbridge/` 只用于识别和实例配置，安装时不会写入游戏目录。

服务器同步探测会检查 Minecraft 端口的下一个端口和 `/.well-known/mossbridge.json`，远程清单及其声明的每个文件下载 URL 都强制使用 HTTPS；仅 `localhost`/回环地址允许 HTTP，便于本地测试。清单必须声明同一个 Minecraft 服务器地址；本地 mods、配置和资源包一致时显示“Mossbridge · 已同步”，有差异时显示“需更新”，可在界面内一键下载并校验。服务端发布工具见 [tools/server-cli](tools/server-cli/README.md)。

## 自动更新

启动器使用 Tauri updater，更新端点为 `https://github.com/baicaibucai1/Mossbridge/releases/latest/download/latest.json`。发布包使用 minisign 签名，公钥写在 `src-tauri/tauri.conf.json`，私钥只保留在受保护的发布环境中，不进入仓库；`requireSignedVersion` 已启用，更新器会拒绝未绑定当前版本或版本不匹配的签名。CI 的 tag 发布使用 Tauri CLI `2.13.0` 的 `tauri signer sign --app-version` 生成 `.sig`，再用配置中的公钥和固定版本的 minisign 校验安装包；Tauri CLI 当前没有 `signer verify` 子命令，任何签名或清单校验失败都会阻止发布。GitHub Release 会同时上传安装包、`.sig`、`latest.json`、启动器 CLI、服务端 CLI 和 `SHA256SUMS.txt`。

测试或迁移时可以用 `MOSSBRIDGE_HOME`（兼容 `MC_LAUNCHER_HOME`）覆盖游戏数据根目录。

HTTP 客户端会依次读取 `MOSSBRIDGE_PROXY`、`MC_LAUNCHER_PROXY`、`HTTPS_PROXY` / `HTTP_PROXY` 等环境变量；Windows 下环境变量为空时，读取当前用户的系统代理设置。Java 安装器会复用同一个代理地址，因此安装版不需要额外配置环境变量。系统代理包括需要认证的地址时，Java installer 目前只传递主机和端口，不传递认证凭据。手动配置示例：

```powershell
$env:MOSSBRIDGE_PROXY = "http://127.0.0.1:7890"
```

## 下一步

任务运行时、服务器同步的 `InstallPlan`、部分统一下载器、分级完整性缓存、每实例 manifest、Full 独立运行时、稳定整合包 ownership、整合包/服务器同步的增量更新、实例列表重命名/复制/删除、普通实例创建向导、真实版本/加载器目录、本地模组管理和 Modrinth 事务安装，以及 CLI Ctrl+C/SIGTERM 协作取消已经落地。仍在推进的是已有实例的版本/加载器切换界面、Modrinth 已安装模组更新检查、加载器和原版安装的统一下载、完整 `InstallPlan` 迁移、统一任务表驱动前端，以及 CLI/Tauri 能力进一步下沉；CurseForge 无 project ID 的回退 owner 仍会在项目集合变化时产生保守冲突，详见 [架构文档](docs/architecture.md)。NeoForge 登录桥接仍需要在实际 NeoForge 服务端完成联调；微软登录真实联调需要自有 Azure 应用 client ID，并确认应用获准调用 Minecraft Services。
