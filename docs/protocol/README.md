# Moss 启动器与服务端协作协议

V2 公开发现与离线预览 · [协议与准入](v2.md) · [发布、展示与诊断](content.md) · [历史任务与验收条件](tasks.md)

## 先确定谁能决定什么

启动器可以独立创建普通实例，下载游戏、加载器和 Mod，导入整合包，登录账户并启动单人游戏。**添加游戏地址、开启自动加入、订阅服务器管理是三次独立选择。** V2 网络操作由用户主动检测、确认来源或操作会话触发。普通实例不需要 Moss 服务可用。管理服的准入由游戏端或可信代理执行，不能靠隐藏启动按钮实现。

服务端和启动器在同一工作区独立构建、独立发布。协议版本独立于应用版本。服务端负责身份、准入、发布及可见范围。启动器负责本地实例、文件保护、信任确认和上传许可。一个服务可支持多个渠道。一个受管实例一次只绑定一个来源和渠道。

| 组件 | 本轮可验证的实现 | 边界 |
|---|---|---|
| [mossbridge-protocol](../../crates/mossbridge-protocol/src/v2.rs) | 发现、策略、错误体、发布引用及[清单校验](../../crates/mossbridge-protocol/src/v2/release.rs) | 共享数据和校验，不访问网络或数据库 |
| [server-core](../../crates/server-core/src/lib.rs) | 生成公开描述、根据已核实的事实判定准入 | 纯逻辑，没有验证凭证或签发会话 |
| [server-cli](../../tools/server-cli/src/serve.rs) | 在原服务上显式启用 `GET/HEAD /v2/server` | 普通模式沿用 V1 发布目录。另有[隔离游客服务](../../tools/server-cli/src/serve/guest.rs)，仅回环实验可用 |
| [launcher-core](../../crates/launcher-core/src/server_discovery.rs) 和 [launcher-cli](../../tools/launcher-cli/src/main.rs) | 限制响应大小、比对预期 ID、文本及 JSON 输出 | 不保存绑定，不写实例，不自动探测 V1 |
| [发布计划](../../tools/launcher-cli/src/release_plan.rs) | `launcher-cli server release-plan` 读取本地清单，校验来源与摘要，计算文件差异 | 只读，不联网、应用或回滚 |
| [邀请](../../crates/server-core/src/invitations.rs) | 在内存中处理邀请兑换、撤销与成员关系 | 没有持久化、身份验证或网络入口 |
| [展示数据](../../crates/mossbridge-protocol/src/v2/presentation.rs) 和 [诊断预览](../../crates/launcher-core/src/diagnostic_preview.rs) | 校验展示数据，隔离游客服务支持有权限的会话主动读取纯文本公告。过滤本地诊断内容并生成预览 | 未接入图片下载、授权上传或远程存储 |
| [Tauri](../../src-tauri/src/server_discovery.rs) 与 [React](../../src/components/ServerPackConnection.tsx) | 创建实例和整合包页主动检测，可[保存和撤销来源](../../src-tauri/src/server_sources.rs)，按已确认身份、指定渠道和预期修订预览本地发布清单。隔离实验允许玩家[主动预览在线发布](../../src/components/GuestReleasePreview.tsx) | 持久化仅保存 `origin + serverId`。游客会话凭据只在 Rust 内存中保存。不建立实例订阅，不触发 V1 同步、注册、下载或实例变更 |
| [NeoForge 桥接](../../server-bridge/README.md) | 保留已有登录集成 | 尚无 V2 游戏票据校验 |

### 两端最小验证

在仓库根目录打开 PowerShell。以下示例使用新建的临时目录和回环地址，样例 ID 只用于本地测试。正式服务生成一次独立 UUID 并随私有状态备份，重启或发布时保持不变。

```powershell
cargo build --locked -p mossbridge-server -p launcher-cli
$demo = Join-Path ([System.IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString())
New-Item -ItemType Directory -Path "$demo/input/config" -Force
Set-Content -LiteralPath "$demo/input/config/example.toml" -Value 'example = true'
.\target\debug\mossbridge-server.exe build --root "$demo/input" --out "$demo/public" --name "Discovery Test" --minecraft 1.21.1 --loader-kind neoforge --loader-version 21.1.268 --pack-version 1.0 --server play.example.com:25565
.\target\debug\mossbridge-server.exe serve --root "$demo/public" --accounts-dir "$demo/accounts" --bind 127.0.0.1 --port 35384 --server-id 7ce348fb-b8b9-4253-9e37-7a54f52f9130
```

在第二个 PowerShell 窗口运行。首条返回 `ok=true` 和 `result.capabilities=[]`，第二条应返回非零退出码。验证后在服务窗口按 Ctrl+C。

```powershell
.\target\debug\launcher-cli.exe server discover http://127.0.0.1:35384 --expect-server-id 7ce348fb-b8b9-4253-9e37-7a54f52f9130 --json
.\target\debug\launcher-cli.exe server discover http://127.0.0.1:35384 --expect-server-id 7ce348fb-b8b9-4253-9e37-7a54f52f9131 --json
cargo test --locked -p mossbridge-protocol -p mossbridge-server-core -p mossbridge-server -p launcher-cli -p launcher-core
```

### 验收记录与发布顺序

[ML-L3](../engineering/ML-L3.md) 已通过模拟回环服务与 Tauri 测试运行时验证登录、到期、注销、断网、身份变化和并发撤销。已记住来源可在满足策略时使用[游客会话面板](../../src/components/GuestSessionPanel.tsx)。[后端会话](../../src-tauri/src/guest_sessions.rs)不保存跨进程令牌，不授予游戏或管理权限。详见 [4.1 游客会话联调约定](v2.md#41-游客会话联调约定)。

2026-12-13 在独立 Linux x86_64 临时目录运行 musl 服务端，通过 SSH 回环转发用 Windows CLI 联调。校验了二进制 SHA-256 一致。开启发现后 GET、HEAD、POST 分别得到 200、200、405。关闭后均为 404。ID 匹配时 CLI 成功，错配或未启用时失败。两轮的 `/manifest.json`、`/v1/home`、`/v1/accounts/config` 均为 200。已停止临时进程并移除临时目录。未验证公网 TLS、真实玩家登录或游戏内拦截。

ML-L1 通过 Windows 单线程分包测试、前端类型检查、构建及请求状态测试。把测试机的公开描述放入本机内存回环服务后，Launcher CLI 对正确 ID 返回成功，对错误 ID 拒绝。未通过 GUI 或公网 TLS 验证。服务端管理设备配对与玩家身份分开，管理邀请不能用于玩家登录。

[ML-L2](../engineering/ML-L2.md) 在 Windows 验证了回环发现、显式保存、重建应用状态后读取、拒绝身份变化、撤销和重新确认。Rust 命令返回的 `confirmationToken` 已纳入前端字段契约测试。本地发布预览在临时实例上验证了摘要和路径检查，预览前后实例文件和归属记录一致。未运行桌面界面、真实玩家登录或在线订阅。

1. **已完成** 桌面与 CLI 公开发现、桌面来源确认、纯策略与本地发布计划。部署可直接去掉 `--server-id` 回退，原有 V1 数据无需转换。
2. [ML-L4](../engineering/ML-L4.md) 已通过独立玩家服务进程的 HTTP 回环测试。[ML-L5](../engineering/ML-L5.md) 已通过 4 项[本机 HTTPS 跨进程测试](../../tools/player-https-test/README.md)。[ML-L6](../engineering/ML-L6.md) 新增公告读取，累计通过 5 项 HTTPS 测试。[ML-L7](../engineering/ML-L7.md) 已在隔离服务验证只读发布预览，累计 4 项 HTTP、7 项 HTTPS 跨进程测试通过。当前常规玩家服务未发布 `sessions` 能力。受保护内容目录仍需玩家邀请与身份的事务性存储、会话验证和撤销。
3. **强制入服前**要独立验证真实游戏登录、桥接或代理和直连限制。官方验证未完成时禁止宣告对应模式可用。
4. **开放写入前**要跑通过期计划、删除、保护、跨来源冲突、断电恢复和回滚测试。上传另需通过预览与逐次授权验收。

### V1 共存

- [原同步协议](../server-sync.md) 的公开清单和文件、[首页 HTML](../../README.md) 的 `/v1/home`、公开资料和皮肤继续保留。`--access-key` 保护 V1 包目录及登记等指定操作，无法保护整个发布目录。V2 私有内容、账户库、邀请、诊断和备份放在所有公开目录及代理静态映射之外，不能以 V1 路径重新提供。
- [现有账户模式](../accounts.md) 中 `mixed` 表示托管账户与游客共存。V2 的两条身份分支独立配置。旧设备证明、目录密钥和换绑码不能自动获得 V2 登录权。保留旧数据，重新确认来源、验证原账户并显式迁移，失败时不改原记录。
- V1 检查可能写入实例元数据。V2 发现与预览不写，绑定、应用、换源分别确认。已订阅的实例遇到错误时不自动切到 V1 或游客。用户仍可独立启动本地游戏，受控服务器照常在入服时核验。
- 旧 `pack:…`、`server:<地址>` 与 V2 文件归属不能互推。优先创建独立实例。将来显式迁移需展示来源与差异、核对旧记录和当前哈希、备份并事务提交。不能仅凭文件同名、字节相同、UUID 相同或地址相同自动认领。
