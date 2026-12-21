# Moss 启动器

面向 Windows 10 / 11 x64 的 Minecraft Java 版启动器。你可以为不同存档和整合包建立独立实例，管理 Java、模组和游戏设置，也可以邀请异地好友加入自己的单人世界。

**源码版本 0.1.4** · [下载公开发行版](https://github.com/baicaibucai1/Moss-Launcher/releases/latest) · [快速开始](#快速开始) · [好友联机](#好友联机) · [实例维护](#备份恢复和增量更新) · [故障排查](#故障排查) · [自动更新](#自动更新) · [开发与构建](#开发与构建)

![Moss 启动器首页，显示松林生存服、游戏版本、在线人数与启动入口](docs/screenshots/home.jpg)

## 快速开始

1. 在 [GitHub Releases](https://github.com/baicaibucai1/Moss-Launcher/releases/latest) 下载 `Moss_版本号_x64-setup.exe` 并安装。普通玩家只需安装包，两个 CLI 供开发者和服主使用。本文介绍当前源码，公开版的功能以对应发行说明为准。
2. 打开顶部「实例列表」，选择「创建实例 → 下载游戏」。先选择 Minecraft 版本，再按需选择 Fabric、Forge 或 NeoForge。单人游戏可留空服务器地址。
3. 检查 Java 和隔离选项，点击「创建并安装」。例如 Minecraft 1.21.1 需要 Java 21。若下载中断，在原实例点击「继续下载」可复用已校验的文件。
4. 回到首页，点击「实例管理」调整当前实例，或打开「模组管理」查看已安装模组。确认账户与运行环境后启动游戏。

未安装游戏时，首页显示「下载游戏」。点击后只下载和安装，完成后再点「启动游戏」或「进入服务器」。下载中断后可点「继续下载」，文件不完整时可点「修复游戏」。点击进度可打开「下载与任务」，文件计数与百分比对应当前步骤。

### 页面与操作

![桌面版单行顶栏，左侧为后退、前进和主导航，右侧为账户和窗口按钮](docs/screenshots/titlebar.png)

桌面版的导航、账户和窗口按钮在同一行。拖动「设置」和账户之间的空白可移动窗口，双击可最大化或还原。窗口较窄时，点击头像仍可进入账户页，点击「任务」可查看详细进度。

用 `Alt + ←` 后退、`Alt + →` 前进。返回页面时会恢复搜索词、筛选和滚动位置。点击当前页的导航按钮可回到页首。

- **切换实例**　点实例行切换启动目标。行旁的「模组管理」和「实例维护」只操作该行。点「更多」可以编辑首页、修复、重命名、复制、导出或删除实例。
- **联机换实例**　在「好友联机」右上角选择实例，切换后会自动返回，已输入的邀请码仍在。
- **下载与排错**　首页和任务页的「下载资源」都对应当前实例。顶部「任务」显示活动进度，点失败提示里的「查看任务」可直接查看失败和取消记录。
- **修改服务器**　在「设置 → 服务器」核对实例名称，填写地址并点「保存地址」。清空后点「解除绑定」。切页会保留草稿，关闭启动器后草稿失效。

### 常用入口

| 想做什么 | 在哪里操作 |
| --- | --- |
| 和异地好友玩单人存档 | [好友联机](#好友联机) → 创建房间，或粘贴好友的邀请码 |
| 备份世界、恢复快照、复制配置或更新整合包 | [实例列表 → 实例维护](#备份恢复和增量更新) |
| 检查冲突、批量更新或回退模组 | [首页 → 模组管理](#批量更新和版本回退) |
| 调整画质和内存、匹配性能模组或查看游戏报告 | [首页 → 实例管理](#游戏性能优化) → 性能优化、性能模组、超分与插帧或游戏报告 |
| 更换深色模式、强调色或壁纸 | [设置 → 外观](#启动器外观) |
| 查看服务器公告或管理服务器 | [首页公告与服主管理面板](#服务器管理与公告) |
| 查看下载进度或诊断异常退出 | [下载与任务、崩溃分析](#故障排查) |

[程序截图](#程序截图) · [项目结构](#项目结构) · [开发计划与验收记录](docs/roadmap.md) · [完整文档索引](#文档)

## 游戏性能优化

在「首页 → 实例管理」左侧选择「性能优化」查看硬件和内存建议。所有调整默认关闭。建议先勾选「保存游戏报告」并确认应用，游玩一段时间并退出游戏，再到「游戏报告」查看结果。

- **性能优化**支持按可用内存和模组数量调整 Java 堆上限，也可以单独选择节能、均衡、极致性能、高画质或自定义画质。点击「确认应用」后生效。「恢复原设置」撤销方案及六项画质调整，保留其他游戏设置。
- **性能模组**按当前游戏版本和加载器匹配 Modrinth 正式版，勾选后统一检查依赖与冲突。安装前建议创建实例快照。
- **游戏报告**保留最近 8 次本地记录。可选模组 Moss Performance 1.3.0 提供平均 FPS、1% Low、P99 帧时间和模组版本对比，也可开启自适应视距或后台限帧。
- **同场景视距试验**在「实例管理 → 性能优化」开启报告并关闭自适应视距。同一区域两次持续低帧时可试降两个区块，Moss 会验证效果，未达标自动回退。这里也能查看显存、显示器与游戏实际使用的显卡。
- **轻量模式**默认在游戏运行时收起首页海报，暂停内存和服务器状态轮询，保留联机与进程监控。可在「设置 → 游戏偏好」关闭。已安装模组按每页 50 项展示，搜索覆盖全部已扫描项。
- **超分与插帧**为 1.21.1 NeoForge 提供第三方实验模组的安装预检。Super Resolution 支持超分，Wisteria 为兼容的 NVIDIA 显卡提供 DLSS 帧生成。安装后需在游戏内配置。FSR 和 XeSS 帧生成尚未接入。

独立模组适配 Minecraft 1.21.1 和 NeoForge 21.1.268 起的 21.1 系列。服主可以单独安装在服务端，通过本机管理面板查看 TPS、MSPT 和堆内存趋势。详见[安装、采样与恢复说明](docs/performance.md)。

## 好友联机

房主的电脑运行世界，异地好友凭邀请码加入，无需单独租用 Minecraft 服务器。双方先确认游戏版本、加载器和模组兼容，联机期间保持启动器运行。房主退出世界后，本次联机结束。

| 联机方式 | 邀请码 | 使用说明 |
| --- | --- | --- |
| 自动选择（默认） | 所选通道的邀请码 | 先用 Iroh。开房时无法生成邀请才尝试陶瓦，已发出的邀请不会自动换线。 |
| 双通道 | `MOSS-A-1-…` 或 `U/…` | 房主同时开启 Iroh 和陶瓦。两条线路就绪后复制双通道码，Moss 好友连接失败可自动尝试陶瓦。 |
| 陶瓦联机 | `MOSS-T-1-…` 或 `U/…` | 给新版 Moss 好友复制 Moss 邀请码，给其他陶瓦客户端复制陶瓦码。首次使用下载约 8 MB 的官方组件，请只开放一个世界。 |
| Moss 联机（Iroh 试用） | `MOSS-2-…` | 双方使用新版 Moss，加入方可查看直连或中继状态和延迟。 |

1. **房主**从 Moss 启动游戏，进入单人世界，按 Esc →「对局域网开放」→「创建局域网世界」。聊天栏出现端口号后，回到顶部「好友联机」创建房间。把邀请码私发给可信的好友。Moss 联机找不到世界时可以手动填写端口。
2. **好友**选择游戏版本和加载器匹配的实例，粘贴邀请码，点击「连接并加入游戏」。新版 Moss 邀请会自动比对房主已启用的模组。匹配时直接启动游戏并进服，缺少时可选「下载并加入」。Moss 从 Modrinth 查找相同文件，校验后添加到当前实例。已停用、冲突或找不到的模组请手动核对。
3. **如果游戏已经运行或没有自动进服**，复制加入方房间页显示的本地地址，在 Minecraft 的「多人游戏 → 直接连接」中粘贴。这个地址只供加入方本机使用。

**环境有差异时**，可以切换到现有实例，或创建独立的「临时联机」实例。安装所需模组前会再次询问。Moss 会列出本机额外模组，保留原文件。临时实例会保留在实例列表，确认不再需要存档后可用「更多 → 删除」清理。常用好友仅记录昵称和关联实例，下次仍需好友给出有效邀请。

**连接中断时**，单独使用 Iroh 会尝试重连两次。双通道优先连接 Iroh，首次连接约 12 秒未就绪或连接意外中断时尝试原生陶瓦线路。备用线路、`U/…` 和旧版 `MOSS-1-…` 都不含清单，使用备用线路时需手动核对环境并加入。已运行的游戏可用新地址重新连接。

Iroh 邀请两小时内可重复使用，双通道码中的陶瓦部分可能持续有效，结束时请关闭房间。直连时双方可见彼此的网络地址。两种方式都会使用公共节点辅助连接，Iroh 无法直连时可能经限速中继传输。Windows 可能会询问是否允许陶瓦或其内置的 EasyTier 访问网络。

**验证范围**　两种引擎此前均通过同机模拟世界测试。本阶段复测了 Iroh 公共节点辅助的同机连接，双通道切换使用模拟线路验证。没有第二位玩家时，开发者可以运行[单机联机测试](docs/friends-p2p.md#单机联机测试)，模拟一位房主和两位好友。跨运营商穿透、真实双通道切换和游戏进服仍待实测。

## 服务器管理与公告

服主可以通过[服务端 CLI 与本机 Web 面板](tools/server-cli/README.md)发布公告、查看运行概览、管理玩家账户、校验发布文件和更新或回滚服务端模组。管理面板需要独立密钥，默认地址为 `http://127.0.0.1:38481/`。

| 服主想做什么 | 操作与注意事项 |
| --- | --- |
| [减少重复校验和下载](tools/server-cli/README.md#增量发布和流量设置) | `publish` 默认复用未变动文件的 SHA-256。迁移文件或怀疑缓存异常时加 `--full`。客户端每次都向服务器确认清单是否变化，并在本地核对文件。 |
| [限制更新流量](tools/server-cli/README.md#增量发布和流量设置) | 更新文件和整合包共享下载名额，默认最多 8 个并发下载，带宽不限。可在 `mossbridge.json` 中设置 `limits.maxDownloads` 和 `limits.bandwidthKib`，重启更新服务后生效。 |
| [排查游戏服务器卡顿](tools/server-cli/README.md#可选的游戏性能采样) | 服务端可选装 Moss Performance 1.3.0，默认统计超过 50 ms 的游戏刻。需要定位负载时运行 `mossbridge-server diagnose --dir ./realm`，按维度采样实体和区块 60 秒。玩家无需安装。 |
| [定时备份模组与配置](tools/server-cli/README.md#定时备份和恢复) | 单独运行 `mossbridge-server backup --dir ./realm --every-minutes 60 --keep 7`，立即检查一次，之后每小时检查，保留最近 7 份。**世界存档不在定时备份范围内，须停服后单独备份。** |

以上示例中的 `./realm` 指服主的项目目录。服务端优化已在本地模拟下载负载下验证，真实游戏服务器的性能数据仍待收集。

绑定服务器后，首页有新公告时可点击「公告」查看。点击延迟可查看运行状态和最近查询时间，点击在线人数可查看服务器公开的玩家样本。

在独立实例执行服务器同步时，启动器会恢复中断的同步事务、补齐缺失文件，并尝试修复本服管理的空文件或截断模组。只有服务器仍提供相同摘要的原版 JAR，且已有内容与原版前缀一致时才提交修复。用户修改和其他来源的文件仍受保护。

## 程序截图

以下截图来自 Web 预览，使用示例实例、服务器和内存数据。点击图片可看原图。桌面版另有[窗口控制按钮](#页面与操作)，通过 Tauri 读取系统信息、管理本地文件和启动游戏。

| [实例列表](docs/screenshots/instances.jpg) · 管理全部游戏环境 | [模组管理](docs/screenshots/mods.jpg) · 按版本与加载器筛选 |
| --- | --- |
| [![三个独立实例及其管理操作](docs/screenshots/instances.jpg)](docs/screenshots/instances.jpg) | [![Modrinth 搜索结果和 Sodium 的兼容版本](docs/screenshots/mods.jpg)](docs/screenshots/mods.jpg) |
| **运行内存** · 查看物理内存、可用量和游戏分配 | **实例隔离** · 选择运行库与资源的存放位置 |
| [![当前实例的内存分配与建议值](docs/screenshots/memory.jpg)](docs/screenshots/memory.jpg) | [![标准隔离、完全隔离和共享目录](docs/screenshots/isolation.jpg)](docs/screenshots/isolation.jpg) |
| **设置** · 外观和默认偏好 | **服务器** · 当前实例的绑定与自动加入 |
| [![设置分组与主题预览](docs/screenshots/settings.jpg)](docs/screenshots/settings.jpg) | [![当前实例的服务器地址编辑](docs/screenshots/binding.jpg)](docs/screenshots/binding.jpg) |

## 当前实例管理

首页底部的「实例管理」只编辑当前实例。顶部「实例列表」用于创建、切换、重命名、复制、导出和删除实例。

切换栏目时，常规设置和性能方案的草稿会保留。栏目旁的小圆点表示尚未保存。「保存设置」保存运行内存、游戏偏好和实例隔离，「确认应用」单独保存性能方案。有未保存的修改时，按 Esc 或点右上角关闭会让你选择「继续编辑」或「放弃修改」。

- **运行内存**可跟随全局设置、自动分配或手动指定。物理内存是电脑安装的容量；当前可用是 Windows 还能分配的物理内存；游戏分配是下次启动的 Java 最大堆内存。手动范围为 512 MB 到 16 GB。推荐值会结合系统可管理的总量和当前可用量计算。
- **游戏偏好**可单独设置游戏语言、启动窗口分辨率、主音量和鼠标灵敏度。按实例 ID 保存在本机，恢复全局偏好不会切换目录。
- **实例隔离**决定哪些文件共用。非默认的独立实例可在标准隔离与完全隔离之间切换，游戏目录保持不变。切换后如果缺少运行文件，按按钮提示下载或修复游戏。游戏运行或其他任务进行中时请等待任务结束。

| 隔离模式 | 存档、模组、配置 | 游戏版本、运行库、资源 |
| --- | --- | --- |
| 标准隔离 | 实例独立 | 共享缓存 |
| 完全隔离 | 实例独立 | 实例内的 `.runtime` 目录 |
| 共享目录 | 与默认实例共用 | 共享缓存 |

默认实例固定使用共享目录。为避免混用存档，已有实例不能直接切入或切出共享目录。

### 备份、恢复和增量更新

退出游戏，打开「实例列表 → 实例维护」。建议在确认游戏能够正常启动后创建一次手动快照。

| 入口 | 用法 |
| --- | --- |
| 世界存档 | 选择世界手动备份，或开启启动前自动备份。默认关闭，每个世界保留最近 5 份自动备份。备份失败时启动会暂停，可检查可用空间或关闭自动备份。 |
| 快照与回退 | 点击「比较与恢复」查看相对当前实例或另一份同类快照的差异。可单独恢复模组、配置与脚本、资源包与光影、画质六项或启动偏好。模组变更和整合包更新前各保留 5 份回退点。 |
| 跨实例复制 | 选择游戏版本和加载器类型相同的独立实例，复制模组或配置与脚本。跳过同名文件、已识别的重复模组及目标受管文件。复制后检查依赖。 |
| 整合包更新 | 选择同一项目、格式、游戏和加载器版本的新版文件。只支持有唯一整合包来源记录的独立实例。请核对来源，部分包没有稳定的项目编号。更新保留受保护或本地修改的文件，并移除新版不再需要的未修改旧文件。 |

备份位于启动器数据目录的 `backups/<实例 ID>`。新快照按 SHA-256 查找本实例最近 5 份带索引的快照中相同的内容。在支持硬链接的文件系统上复用备份文件，其他情况独立复制。游戏目录与快照之间不建立硬链接。界面的逻辑大小是文件大小总和，创建时复用量不等于删除后可释放的空间。请勿直接编辑备份文件，同一内容可能由多份快照共享。

恢复要求游戏版本、加载器和隔离模式一致。先以「当前实例」为基准检查补回、替换和移除清单，再选范围确认。恢复前会保留回退点，手动快照与恢复前的副本可自行清理。共享目录内的文件恢复会影响所有共用实例。整合包升级失败时文件事务会尝试回滚，更新前的快照也会保留。

- 「全部快照文件」包括整个 `options.txt`，会移除所选范围内之后新增的文件。「画质六项」只恢复渲染距离、模拟距离、帧率上限、图像品质、粒子和阴影，保留键位与音量。
- 新版手动快照与整合包更新前快照可单独恢复「启动偏好」，包括实例的内存分配、窗口大小、语言、音量和鼠标灵敏度。未覆盖项沿用当前全局默认值。不会导入 Java 路径、自定义 JVM 命令行或账户。旧版快照仍可恢复文件。
- 世界存档独立备份。实例快照不包含存档、游戏运行库或全局设置。磁盘损坏仍可能影响多份快照，重要存档建议另存一份到其他设备。

### 批量更新和版本回退

打开「模组管理 → 检查更新」，选择「批量更新」，每次最多选择 32 个项目。只有已启用、未被修改且通过兼容性检查的 Modrinth 受管模组才会进入候选列表。仔细核对联合依赖计划，再确认替换。通过单个模组的「版本」选择较早的兼容版，或在「实例维护 → 快照与回退」恢复更新前的整组模组。两种操作都保留世界进度。

「检查兼容性」显示冲突文件和修复建议。点击文件名可以筛选对应模组，缺少前置时可直接搜索。静态检查无法覆盖所有运行时冲突。

### 模组安装遇到版本冲突

在「模组管理 → 获取模组」中选择兼容版本，查看安装计划。即使 Minecraft 和加载器都匹配，模组也可能指定某个依赖的确切版本。如果替换现有版本需要额外授权，启动器会停止安装。请核对依赖版本，优先选择与现有模组兼容的发行版，或新建独立实例测试。

## 项目结构

下图展示桌面端、命令行工具和共享 Rust 模块的主要依赖关系。单人游戏不需要部署服务端。

```mermaid
flowchart TD
    UI["React / TypeScript · src"] -->|Tauri IPC| Desktop["桌面命令、实例与窗口 · src-tauri"]
    Desktop --> Core["客户端核心 · launcher-core"]
    Desktop --> Friends["好友联机 · 陶瓦 / Iroh"]
    ClientCLI["客户端工具 · launcher-cli"] --> Core
    Core --> Local["Java、下载校验、模组与游戏启动"]
    Core --> Protocol["共享数据结构与校验 · mossbridge-protocol"]
    Desktop --> Protocol
    ClientCLI --> Protocol
    ServerCLI["私服工具 · server-cli"] --> ServerCore["服务发现与准入 · server-core"]
    ServerCore --> Protocol
    ServerCLI --> Protocol
    Core -.->|可选的私服同步| ServerCLI
```

- [桌面界面](src/) 和 [Tauri 命令](src-tauri/src/) 负责用户操作、实例状态和系统集成。
- [客户端核心](crates/launcher-core/)、[服务端核心](crates/server-core/) 和 [协议库](crates/mossbridge-protocol/) 组成共享的 Rust 工作区。
- [客户端 CLI](tools/launcher-cli/) 用于调试和自动化，[服务端 CLI](tools/server-cli/) 用于生成清单、发布文件和管理账户。[NeoForge 登录桥](server-bridge/) 单独使用 Gradle 构建。

## 故障排查

| 现象 | 建议操作 |
| --- | --- |
| NeoForge 1.21 系列安装时无法解析客户端映射 | 在原实例重试安装。Moss 会先核对 Mojang 映射文件的大小和 SHA-1，重新下载不匹配的文件。 |
| 旧版 Moss 报「NeoForge 安装器未生成完整客户端文件」，日志却显示安装成功 | 更新 Moss 后，从实例列表对原实例重试安装。新版按安装清单识别两种补丁 JAR 路径，保留已校验的下载。 |
| 首页停在「正在准备」 | 打开「下载与任务」，查看当前校验、账户验证或备份步骤。大型世界的首次自动备份可能耗时较长。 |
| 更新模组后进不了游戏 | 从「管理模组」打开兼容性检查。若出现重复模组，保留兼容的一份。仍无法启动时，在「实例维护 → 快照与回退」恢复更新前的模组。 |
| 无法写入存档或提示文件被占用 | 检查磁盘空间和目录权限，等其他游戏或同步程序正常退出。不要强行删除存档锁。 |
| Java 启动失败或端口被占用 | 核对 Java 主版本和自定义 JVM 参数。遇到端口冲突时，检查是否重复启动了实例，或改用空闲端口。 |

异常退出时可用「复制诊断信息」保存原因、建议和日志摘录。诊断会过滤常见敏感行，分享前仍请检查内容。原始日志位于实例目录的 `logs/latest.log` 和 `crash-reports/`。

### 0.1.4 游玩测试

1. 打开「实例列表 → 创建实例 → 下载游戏」，选择 Minecraft 1.21.1 和原版，留空服务器地址。首次下载需要联网，按提示选择或安装 Java 21。
2. 启动游戏，创建一个临时单人世界，保存退出。重新打开同一实例，确认世界和设置仍在。
3. 另建一个 Fabric 实例，在模组管理中从 Modrinth 安装兼容的模组，检查依赖后启动。使用新世界测试，避免用不同加载器打开已有存档。

这一版按目标版本匹配 Java，支持在原实例重试安装。启动器会把空白或结构损坏的版本清单、长度与声明不符的客户端 JAR 标为需要修复。实例列表只做轻量检查，无法识别所有同长度的文件损坏。诊断预览现在保留 `26.1` 等新版版本号，尚未接入服务器上传。

反馈问题时，请附上实例名称、游戏与加载器版本、Java 主版本和复现步骤。请移除令牌、私服地址、聊天记录和个人路径。

## 常规游戏创建

在「实例列表 → 创建实例 → 下载游戏」中，先选 Minecraft 版本，再从卡片总览选择加载器。默认安装原版。点 Forge、NeoForge 或 Fabric 会选中该加载器并列出兼容版本，点具体版本返回总览。一次只能使用一种加载器，点击「恢复原版」可取消选择。Java、隔离模式和服务器各自有独立卡片。实例名留空时会跟随所选版本自动生成。

NeoForge 按 Minecraft 的具体版本筛选。例如 `1.21.1` 对应 `21.1.x`，`26.1` 对应 `26.1.0.x`，`26.1.1` 对应 `26.1.1.x`。如果目录中只有测试版，选择页会明确提示。切换游戏版本会重新选择兼容的加载器版本。

在「设置 → 下载设置 → Minecraft 下载源」选择下载方式。选择会保存在本机，重新打开「新建实例」后可看到清单来源。点击「刷新」可重新联网获取。请求失败时有缓存就显示缓存提示，没有缓存则显示错误并等待手动重试。

| 选项 | 下载顺序 |
| --- | --- |
| 自动选择（默认） | 根据本次运行中同类请求的耗时、吞吐量与成功率分配不同文件，故障源短暂冷却后再试 |
| 国内镜像优先 | 先请求 BMCLAPI，失败后尝试官方源 |
| 仅使用官方源 | 不使用 BMCLAPI，适合希望只信任官方版本清单的用户 |

下载设置覆盖 Minecraft 版本清单、客户端、运行库和资源文件，也适用于 NeoForge 版本列表、Forge 和 NeoForge 安装器，以及支持的 Maven 依赖。资源文件和 NeoForge 依赖最多同时处理四个文件。自动模式会在下载失败或摘要不符时尝试另一来源。「仅使用官方源」会关闭 Minecraft 镜像回退。

BMCLAPI 是第三方镜像。NeoForge 21.10.64 和 21.1.268 的安装器使用已核对的官方 SHA-256，其他版本仍需先从官方获取校验值。Moss 不会运行无法验证的安装器。

**断线后如何继续安装**

1. Moss 先校验已有文件。支持续传的公开游戏文件、安装器和便携 Java 包会保留断点。服务器不支持续传或返回错误的分段时，只重新下载受影响的文件。拼接后仍须通过完整校验。
2. 遇到临时网络故障、超时、文件大小或摘要不符，游戏安装会额外尝试一轮。主动取消后不会自行重启。磁盘、权限或手动 Java 配置问题需要先按提示处理。
3. 在「任务」查看换源、续传和修复结果。点击「重试安装」可回到原实例。重启后在「任务 → 待恢复的安装」点「继续安装」，也可从实例列表继续。已有存档和实例无需删除。

Windows x64 安装 Forge 或 NeoForge 时会先查找匹配的 Java。缺少兼容环境时，Moss 会尝试下载受管理的便携 Temurin JRE，不修改系统环境或覆盖实例手动指定的 Java 路径。下载源设置仅控制 Minecraft 相关请求，Java、账号和服务器同步各自使用独立来源。

从「实例列表 → 创建实例 → 下载游戏」选择版本和加载器。默认显示正式版，可搜索 Mojang 官方版本、切换「快照与 Beta / Alpha」或显示全部历史版本；本地版本标记为「已安装」。新实例名称可留空并自动按 Minecraft 版本及加载器命名。服务器地址可留空；自动加入是独立选项，不会因填写地址而自动勾选。加载器按 Minecraft 版本筛选，优先推荐稳定版；无兼容版本和目录错误会显示原因，换游戏版本后重新查询。Java 需求从版本元数据读取。若本地缺少适合 Java，会提示下载 Temurin；Forge/NeoForge 也可以先安装游戏，再补 Java 并在实例列表中点「修复游戏」。创建窗口和任务页会显示阶段、进度和实时下载速度。下载资源时可以修改实例名并点击「保存名称」。取消后保留已校验的文件，可在原实例上点「继续下载」。已安装的 Modrinth 搜索、依赖解析和事务安装仍可从实例页按版本与加载器自行管理，不强制捆绑额外模组。

新建游戏默认使用标准隔离，启动内存默认跟随全局设置。已有实例的重命名、复制、删除和整合包待安装回收策略保持不变；默认实例和用户数据不会因安装失败自动删除。Java 按客户端主版本与实例加载器 profile 选择。便携 Temurin 安装器支持 Windows x64；非 Windows 用户必须自行配置合适的 Java。尚未在本轮验证 snapshot、各个历史 Alpha/Beta、大量内存配置或长时间断网重试。

本轮真实安装验证在 `.tmp/minecraft-smoke` 隔离目录完成：Minecraft 1.21.1 Vanilla、Fabric 0.20.1、Quilt 0.24.0、NeoForge 21.1.268 安装成功，Temurin Java 21 安装成功。Forge 52.1.20 已从官方目录选出，但其 Maven 安装器 SHA-256 endpoint 超时；现有安全策略拒绝退回 SHA-1，故 Forge 安装未完成。没有启动游戏，也没有更改原有游戏数据。浏览器预览不代表 Tauri 桌面运行时的全路径端到端安装测试。

## 文档

- [开发计划与阶段验收](docs/roadmap.md)
- [页面职责、保存与返回规则、交互回归测试](docs/interaction.md)
- [Moss 启动器架构与 V1 范围](docs/architecture.md)
- [V2 服务发现、准入与发布计划（含本地联调和实现进度）](docs/protocol/README.md)
- [好友联机（陶瓦与 Iroh）](docs/friends-p2p.md)
- [客户端同步协议](docs/server-sync.md)
- [微软登录](docs/microsoft-auth.md)
- [服务器账户与皮肤](docs/accounts.md)
- [发布与签名](docs/release.md)
- [NeoForge 登录桥接](server-bridge/README.md)
- [Spike 计划](docs/spike-plan.md)
- [应用图标](app-icon.svg)
- [界面标志](src/assets/mark.svg) · [Moss 字标](src/assets/wordmark.svg)

## 启动器外观

在「设置 → 外观」选择浅色、深色或跟随系统，切换强调色、背景图片和显示强度。更改会立即生效并保存在本机。自选图片支持 JPEG、PNG 和 WebP，启动器只保存缩放后的副本。「恢复默认」会清除自选背景并恢复浅色和默认橙色，不改变各实例的首页封面。

## 首页与实例封面

点击左上角的 Moss 标志返回首页。点击实例名打开快速切换菜单，或用封面两侧的箭头切换实例。点击头像组或在线人数可查看游戏服务器公开的玩家名单，服务器可能只返回部分名字。CLI 提供公开皮肤时，首页最多显示三个头像。点击延迟或版本栏可查看服务器简介、运行环境和进程。下载图标打开任务与日志，右上角头像打开账户。

点击延迟旁的铅笔或「实例列表 → 编辑首页」选择首页来源。设置按实例 ID 存在本机 WebView 的 IndexedDB 中，不上传到服务器，不随整合包导出。启动时仍显示过桥动画。

- **跟随服务器**。新实例默认使用此模式。桌面端从已绑定的 CLI 或与当前游戏地址匹配的清单来源读取公开的 `GET /v1/home`，不带账户凭据，不跟随重定向。停留在首页时每 5 分钟刷新，也可以点击刷新按钮。服务器没有提供网页、超时或内容无效时，回退到明信片。
- **自定义网页**。直接修改 HTML 或导入单个 `.html` 文件，预览后保存。此模式不请求服务器首页。
- **明信片**。旧版已保存的封面保持此模式。选择内置场景、浮岛线稿或不超过 10 MB 的本地 JPG、PNG 或 WebP 图片。点击图片可以切换题字，清空标题和寄语后保存可只显示图片。也可在选好备用封面后切回「跟随服务器」再保存。

服主可以将 [松林小报示例](docs/home.html) 复制到 `mossbridge-server serve` 的发布目录，与 `manifest.json` 同级，文件名为 `home.html`。CLI 每次请求读取该文件，修改后无需重启。这个接口公开访问，请勿写入私密信息。使用反向代理时也需转发 `/v1/home`。

如需在账户列表和详情的玩家名旁标记服务器，请把[示例 Logo](docs/logo.svg) 或自制的正方形 SVG 放在同一发布目录，命名为 `logo.svg`（UTF-8，最大 64 KiB）。新版 CLI 通过公开的 `GET /v1/logo.svg` 提供图片，反向代理也需转发此路径。替换后重新进入账户页即可看到更新，未配置时不显示标记。

服主可直接使用[飞艇工坊互动首页](docs/workshop-home.html)。在“跟随服务器”模式下，点击 `<button data-action="news" data-show="news">更新日志</button>` 会显示 `data-view="news"` 面板并隐藏同级面板。只写 `data-show` 可在页面内切换，断网后仍可浏览已加载的内容。每个面板标识应在页面内唯一。

按钮的 `data-action` 必须匹配 `[a-z][a-z0-9_-]{0,47}`。反向代理需转发 `POST /v1/home/click`。请求体仅含按钮标识，如 `{"action":"news"}`。默认 CLI 记录普通点击并返回 `{}`。自建服务可返回 `label`（最多 32 个字符）、`disabled`（布尔值）和 `message`（最多 160 个字符）。消息以纯文本显示在 `<span data-feedback="news"></span>`，响应上限为 2 KiB。

签到按钮使用 `data-action="check-in"`。只有这个点击会附带当前服务器账户的设备凭据，由启动器管理。首次点击可绑定账户，绑定后再点一次签到。反向代理还需转发 `GET /v1/accounts/check-in` 查询今日状态。每日北京时间零点重置，重复签到只计一次。将 `<!-- mossbridge:ranking -->` 放在榜单容器内即可公开展示已签到的启用账户的游戏名、累计和连续天数。按累计天数取前 30 名，每页 3 人。空榜显示标注为示例的两页数据。

两种网页均使用沙箱，支持 UTF-8 单文件 HTML（最多 1 MiB、5000 个元素）、内联 CSS、Base64 内嵌的 PNG、JPEG、WebP、GIF 图片和 `<details>` 折叠内容。脚本、表单、外部资源、页面跳转及嵌套网页均禁用。浏览器预览默认展示三张示例明信片。

## 安装版

```powershell
Start-Process 'target\release\bundle\nsis\Moss 启动器_0.1.4_x64-setup.exe'
```

新安装默认使用 `%LOCALAPPDATA%\Moss 启动器`，从默认路径升级的旧版沿用 `%LOCALAPPDATA%\Mossbridge`。游戏数据位于 `%APPDATA%\Mossbridge\minecraft`，日志位于 `%LOCALAPPDATA%\com.mossbridge.launcher\logs`。应用品牌为 Moss 启动器，`Mossbridge` 数据目录和内部标识继续保留，用于兼容已有实例、凭据和升级数据。

多实例数据布局：

- `%APPDATA%\Mossbridge\minecraft`：默认实例的游戏目录，同时保存共享的 `versions`、`libraries`、`assets`。
- `%APPDATA%\Mossbridge\instances\<instance-id>`：新建实例的游戏目录；Modded 实例共享运行时缓存，Full 实例还会在此保存独立的 `.runtime`，Shared 实例只保存元数据并使用共享游戏根。
- `%APPDATA%\Mossbridge\instances.json`：稳定实例 ID、显示名、目录和当前实例的索引。
- `%APPDATA%\Mossbridge\instances\<instance-id>\.mossbridge\instance.json`：每实例 manifest，保存版本、加载器、服务器、隔离、Java/内存/参数和所有者修订；启动时的内存、语言、窗口与音量可由本机实例偏好覆盖。
- `%APPDATA%\Mossbridge\java\runtime\temurin-<主版本>` 保存启动器管理的 Java，各主版本独立存放在游戏目录之外。

顶部「实例列表」是本地游戏环境的统一入口。新建实例提供「下载游戏 / 导入整合包 / 从服务器获取」三种来源：下载游戏使用真实 Mojang 版本目录和动态加载器版本；导入整合包可扫描服务端 CLI 的 `.mrpack` 目录，也可直接拖入本地 `.mrpack` / `.zip`；从服务器获取复用现有 Moss Server CLI 目录、密钥、校验和安装流程。普通实例可以不填服务器地址并直接启动到单人游戏主界面；服务器地址和自动加入分别管理。每个实例可以打开独立的模组管理，扫描 `mods/` 元数据、启用/禁用、添加本地 JAR，并通过 Modrinth 搜索、解析依赖和事务安装。Modrinth、CurseForge 和元数据完整的完整实例 ZIP 会创建独立实例并安装客户端文件，MultiMC/Prism 当前只做识别与展示。实例可以重命名、复制、删除和导出可重新导入的 `.mrpack`，默认不含存档和个人设置。空闲时关闭主窗口会隐藏到系统托盘。下载时可确认取消任务并等待清理后退出。游戏运行时，关闭窗口或从托盘选择退出会隐藏启动器，游戏继续运行。

首次启动时，如果新数据目录不存在且旧目录 `%APPDATA%\MCLauncher\minecraft` 存在，启动器会优先把整个旧父目录 `%APPDATA%\MCLauncher` 迁移到 `%APPDATA%\Mossbridge`，同时带上 `instances.json`、`instances/`、受管 Java、`server-accounts.json` 和 `launch-session.json`。如果目标父目录已经存在，则只迁移尚不存在的游戏目录和状态条目，不覆盖新目录中的文件；默认游戏目录迁移失败时继续使用旧目录，保证已有客户端仍可启动。

实例记录会保存 Minecraft 版本和加载器。当前默认实例使用 Minecraft `1.21.1` + NeoForge `21.1.268`；通过新建向导下载游戏时会立即安装所选版本和加载器，从整合包或服务端同步清单读到版本信息后也会更新实例记录。加载器安装按实例选择 NeoForge、Forge、Fabric 或 Quilt：NeoForge/Forge 调用官方 installer 的 headless `--installClient` 流程，并强制校验安装器 SHA-256；缺少 SHA-256 时 fail-closed，不降级到 SHA-1。Fabric/Quilt 使用官方 meta profile；日志写入游戏目录下的 `logs/loaders/`。加载器安装和整合包写入使用事务日志，失败会恢复旧版本目录和 `launcher_profiles.json`；安装期间会阻止重复启动任务。

启动器按游戏和加载器所需的 Java 主版本查找运行时。候选来源包括 `MOSSBRIDGE_JAVA`（兼容 `MC_LAUNCHER_JAVA`）、受管运行时、`JAVA_HOME`、Windows 注册表与常见安装目录、`PATH`。Windows x64 用户可按提示安装对应的 Eclipse Temurin JRE。安装前校验 Adoptium 提供的 SHA-256 与文件大小，安装后执行 `java -version` 复验。

## 开发与构建

在 Windows x64 上准备 Rust 1.94 或更高版本、Node.js 22.13.1 或更高版本、pnpm 11.25.0。桌面构建还需要 Windows SDK、C++ 构建工具和 WebView2。首次在仓库根目录安装依赖，然后启动界面预览。

```powershell
pnpm install --frozen-lockfile
pnpm dev
```

打开 <http://127.0.0.1:1420/>。浏览器预览提供三个示例实例，可以切换封面和演示过桥动画，不探测本机 Java，也不会启动游戏。预览的封面设置与桌面版独立。修改 `src/` 后会即时热更新。执行 `pnpm build` 和 `pnpm tauri build --no-bundle` 可验证前端和桌面可执行文件，生成安装包时参见[发布与签名](docs/release.md)。

```powershell
# 桌面开发模式
pnpm tauri dev

# 本地构建未签名的 Windows 安装包
pnpm tauri build --no-bundle -- --locked
pnpm tauri bundle --no-sign --bundles nsis
```

如果 Tauri 下载 NSIS 超时，但本机已有 NSIS 缓存，可先设置：

```powershell
$env:NSIS_PATH = "$env:LOCALAPPDATA\tauri\NSIS"
pnpm tauri bundle --no-sign --bundles nsis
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

根 CI 位于 `.github/workflows/ci.yml`，固定 Rust `1.94.0`、Node.js `22.13.1` 和 pnpm `11.25.0`。本地可离线执行的核心检查为：

```powershell
cargo fmt --all -- --check
cargo test --workspace --locked --offline
cargo clippy --workspace --all-targets --locked --offline -- -D warnings
pnpm install --frozen-lockfile --offline
pnpm build
```

联网时可执行只读 Modrinth 联调（搜索 + 具体版本依赖计划，不写入游戏目录）：

```powershell
cargo run -p launcher-core --example modrinth_smoke
```

Windows runner 需要 MSVC v143、Windows SDK 和 WebView2；完整 CI 还需要联网安装依赖。签名密钥只存放在受保护的 GitHub Environment `release` 中，不写入仓库；普通 push、PR 和不带 tag 的 `workflow_dispatch` 不读取密钥、不发布。从分支手动触发会构建 Windows 安装包和 CLI，在临时运行器测试安装、覆盖安装和签名更新，再上传未签名的 Actions 产物。该产物不能用于自动更新。发布所需 secrets、Environment 审批和完整流程见 [发布与签名](docs/release.md)。

服主运行 `mossbridge-server menu --dir ./realm` 可进入[中文管理菜单](tools/server-cli/README.md)。玩家在「添加账户 → 服务器账户」填写游戏地址，启动器会检查相邻端口和同域名的 HTTPS 服务，并核对服务返回的游戏地址。也可直接填写服主提供的 HTTPS 地址。注册时填写一次性邀请码，成功后保存换绑码。邀请码不会写入本机密钥存储。仅回环地址允许 HTTP。

服务端 CLI 位于 [`tools/server-cli`](tools/server-cli/README.md)，是项目的正式 Rust 组件。它生成内容寻址清单、校验客户端文件并提供文件下载、账户服务和可选的本机管理面板；Linux 发布产物是静态 musl 单文件，不需要 Python 或其他运行时。运行测试：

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

首次安装游戏时会下载版本 JSON、客户端 JAR、运行库、资源和本机库。未登录微软账户时使用离线用户名；登录后启动器会在每次启动前刷新微软令牌并使用正版档案。

**本机默认皮肤**

Windows 桌面版在启动时读取 `%LOCALAPPDATA%\com.mossbridge.launcher\default-skins` 中的 PNG 文件。可使用 `01 - 名称.png` 这样的文件名排序。衣橱会显示这些本机预设，没有指定皮肤的账户默认使用第一张。没有有效文件时沿用内置皮肤。图片无需放进源码或安装包，也不会自动上传。

**披风与鞘翅**

点击右上角头像，选择账户并打开「披风与鞘翅」，导入自己的 PNG 材质。支持 64 × 32 及其整数倍，最大 1024 × 512、512 KiB。切换到「鞘翅」并选择「飞行」可查看展开效果。每个账户在本机单独保存一张自定义材质和穿戴状态。卸下会保留材质，移除自定义不会删除原文件。预览不会更改游戏内外观。

**使用邀请码加入服务器**

1. 请服主私下发来 CLI 地址和一次性邀请码。地址示例为 `play.example.com:35386`，省略协议时默认 HTTPS。
2. 打开「实例列表 → 创建实例 → 从服务器获取」，填入两项。首次注册时可直接编辑预填的「游戏名」，使用 3–16 位英文字母、数字或下划线。点击「绑定并获取整合包」，重名时可保留邀请码重新取名。绑定后请展开并保存换绑码。
3. 下载服主指定的整合包，确认创建。游戏地址、版本、加载器和自动进服设置来自服务器。再次连接时邀请码可留空，同一设备会复用已绑定账户。

服主应分别公布游戏端口和 CLI 的 HTTPS 端口。建议将 CLI 设为游戏端口加一，便于启动器自动发现更新。把公网游戏地址写入项目配置及整合包，重新发布清单并生成整合包。只向玩家发送 CLI 地址和单人邀请码，长期访问密钥由服主保管。详见[服务端 CLI](tools/server-cli/README.md)。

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

首页「下载」合并 Modrinth 与 CurseForge 搜索结果，可按类别下载适配当前 Minecraft 版本的 ZIP 文件。光影保存到实例的 `shaderpacks/`，资源包保存到 `resourcepacks/`，需在游戏内启用。文件会校验长度、SHA-1 和 ZIP 结构，同名不同内容不会覆盖。

「获取模组」会同时按实例加载器和游戏版本搜索两个平台，无需切换平台。仅在 CurseForge 提供的模组下载后先预览 JAR 的兼容性并确认导入，前置需另行安装。作者关闭第三方分发时，请使用项目页。

光影、资源包和 CurseForge 模组默认优先使用 [MCIM 国内镜像](https://www.mcimirror.top/)，请求失败时尝试官方源，也可切换到「仅官方源」。密钥仅发给 CurseForge 官方 API。

游戏异常结束时，启动器会回到前台并显示退出代码、本次崩溃的关键报错和处理建议。「下载与任务」中的「分析最近一次崩溃」可重新查看当前实例已有的崩溃报告。点击「排查模组」可将日志线索和最近的模组变化放在一起查看。

CurseForge 官方 API 和整合包安装需要个人 API key。可以在“设置 → 整合包下载”中保存到 Windows 凭据管理器，也可以设置 `MOSSBRIDGE_CURSEFORGE_API_KEY`；项目不内置任何第三方 key。

服务端 CLI 的 `pack` 命令可以把客户端目录打成带服务器元数据的 `.mrpack`。元数据位于 `overrides/.mossbridge/server.json`，客户端识别后会直接填入服务器地址；从服务端整合包目录下载时，也会使用目录响应中的 `server` 字段作为回退。`.mossbridge/` 只用于识别和实例配置，安装时不会写入游戏目录。

### 模组诊断与副本排查

从「任务 → 模组诊断」可以主动检查当前实例。启动游戏前也会检查依赖、重复模组、游戏和加载器版本、Java、运行端以及已知的渲染功能重叠。遇到风险时可先管理模组，或选择「仍然启动一次」。原实例正常退出后会保存一份本地对照清单，以后可以看到哪些模组新增、变更或移除了。

1. **知道可疑文件时**，点「临时停用」，先看是否引入新依赖问题。可恢复所需前置，或调整勾选范围。
2. **不知道原因时**，点「二分排查」，Moss 会先勾选一半候选。点击「启动排查副本」，尝试复现原问题，再退出游戏。
3. 根据实际观察选择「仍然重现」或「没有重现」。出现不同报错时点「调整范围再试」。支持撤销上一轮、全部恢复和结束排查。多个模组共同触发的故障可能需要交叉验证。

每轮使用独立临时游戏目录，复制保留的模组、配置、脚本与 `options.txt`，复用运行库。不复制原存档、光影包和资源包，不使用自定义启动参数或自动进服。副本无法隔离不可信模组对系统的访问，只应测试可信文件。副本内如果创建了新存档，请按退出提示及时备份整个保留目录。排查进度仅在当前窗口内保留。

服务器同步探测会检查 Minecraft 端口的下一个端口和 `/.well-known/mossbridge.json`，远程清单及其声明的每个文件下载 URL 都强制使用 HTTPS；仅 `localhost`/回环地址允许 HTTP，便于本地测试。清单必须声明同一个 Minecraft 服务器地址；本地 mods、配置和资源包一致时显示“Moss · 已同步”，有差异时显示“需更新”，可在界面内一键下载并校验。服务端发布工具见 [tools/server-cli](tools/server-cli/README.md)。

## 自动更新

启动器启动后会在后台检查 GitHub Releases。也可在「设置 → 启动器更新」手动检查。保存游戏并退出，等待下载和维护任务结束，再选择「立即更新」。下载时会显示进度，校验通过后安装并重启启动器。

- 连接超时可稍后重试，或到[公开发行页](https://github.com/baicaibucai1/Moss-Launcher/releases/latest)下载安装包。
- 签名或版本校验失败时安装会停止，请重新检查更新。只有通过正式签名的版本才能用于自动更新。
- 源码和本地测试包可能与已发布版本同号。相同版本不会触发自动更新。

正式更新通过 [latest.json](https://github.com/baicaibucai1/Moss-Launcher/releases/latest/download/latest.json) 获取安装包地址和签名。开发者可在本地使用一次性密钥执行[更新演练](docs/release.md#本地发行演练)，无需正式私钥。签名流程和完整产物列表见[发布与签名](docs/release.md)。

### 数据目录与网络代理

测试或迁移时可以用 `MOSSBRIDGE_HOME`（兼容 `MC_LAUNCHER_HOME`）覆盖游戏数据根目录。

HTTP 客户端会依次读取 `MOSSBRIDGE_PROXY`、`MC_LAUNCHER_PROXY`、`HTTPS_PROXY` / `HTTP_PROXY` 等环境变量；Windows 下环境变量为空时，读取当前用户的系统代理设置。Java 安装器会复用同一个代理地址，因此安装版不需要额外配置环境变量。系统代理包括需要认证的地址时，Java installer 目前只传递主机和端口，不传递认证凭据。手动配置示例：

```powershell
$env:MOSSBRIDGE_PROXY = "http://127.0.0.1:7890"
```

## 下一步

各阶段进度见[开发计划与验收记录](docs/roadmap.md)。仍需在真实环境中验证以下场景。

- **服务器负载**　对比开启诊断前后的 TPS、每刻耗时、内存与磁盘开销，观察多人同时更新时的带宽占用。
- **好友联机**　按[联机验收步骤](docs/friends-p2p.md)在异地网络和真实游戏中验证双通道切换与断线恢复。
- **账户登录**　微软登录联调需要自有 Azure 应用 client ID，并确认应用获准调用 Minecraft Services。NeoForge 登录桥已在隔离的 1.21.1 服务端验证稳定 UUID、进服和停用拒绝，详见[登录桥说明](server-bridge/README.md)。

开发工作还包括已有实例的版本与加载器切换、统一原版和加载器下载、迁移至 `InstallPlan`，以及让 CLI 与桌面端复用更多逻辑。整合包的文件归属及保护规则见[架构文档](docs/architecture.md)。
