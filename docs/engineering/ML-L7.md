# ML-L7 · 登录后只读预览指定渠道的更新

你负责 Moss Launcher 和隔离玩家服务。直接开发和测试，不重复委派。先核对共享工作树与 `620e290`，阅读 [协议](../protocol/v2.md)、[发布与可见范围](../protocol/content.md)、[现有预览](../../src-tauri/src/server_sources.rs)、[发布校验](../../crates/mossbridge-protocol/src/v2/release.rs)、[回环实验](../../tools/player-https-test/README.md)。保留离线清单预览与公告独立可用。

## 目标与约束

在现有回环实验里，玩家显式选择已信任的来源、已登录的游客会话、一个可见渠道和一个可预览的实例后，可以手动比较服务端当前发布与本地内容。仅返回差异和维护状态。不得下载对象、安装、删改实例、启动游戏、建立自动订阅或签发入服票据。

1. 仅扩展 `--experimental-guest-sessions` 下的合成策略，默认关闭。使用固定样例文件和显式允许的渠道，不按 URL 拼接文件路径。校验成功才声明 `releases`，合格会话获独立的 `release:read`。公告权限与发布权限互不暗示。未启用的新旧实验和正式服务保持原行为。
2. 按草案实现 `GET /v2/channels/{channel}` 和 `GET /v2/releases/{revision}`。首批只提供当前 active，保留其他字段语义，未知状态不可猜值。每次读取先检查会话、策略、范围、资源与来源归属。只给当前主体可见渠道引用的清单，知道 revision 不足以读取。返回原始清单和私有禁止缓存的响应，禁止跳转、路径别名和其他方法。测试 TLS 夹具只增加严格匹配的两个只读路径。
3. Launcher 仅由 Rust 发起受限请求，先复查来源、身份、能力、当前会话、scope 和用户选择。按渠道响应中的 ReleaseRef 核对服务 ID、渠道与原始摘要，按字节流限制清单为 2 MiB。复用 `ReleaseManifest::verify`、`plan_server_release` 和现有只读实例检查。对照开始与交付时的目标、会话和引用，发布切换后丢弃旧计划。401 清除该次登录，403 停止相关读取，不能影响新登录或无关授权。不得将令牌、私有清单原文或本地绝对路径交给网页。
4. 在已有页面提供「预览服务器更新」的显式入口。展示渠道、版本、维护状态、变更和冲突数量、截断与无法核对原因。无权限时不发送私有请求。切换实例、撤销来源、注销与到期须清空旧结果，慢响应不能覆盖新目标。普通实例和离线预览照常工作。
5. 通过真实进程 HTTP 和 HTTPS 测试覆盖成功、无授权零请求、公告与发布权限分离、注销、越渠道、引用变化、摘要不符、超限、重定向、并发与取消。比较实例、存档、归属及配置文件完整前后快照。无下载、无写入、无私有数据泄漏。补前端无界面回归。

## 所有权与交付

仅改 `tools/server-cli/src/serve/guest*`、`tools/player-https-test/`、`src-tauri/src/guest_sessions*`、`src-tauri/src/server_sources.rs`、必要命令注册、`src/api.ts`、相关组件、样式与前端测试。复用已有依赖和共享协议，禁止改 Cargo 清单和锁、管理端、ServiceLink、工作流和版本。如协议不足，记录缺口，不自行扩权。

逐包对 `mossbridge-server`、`mossbridge-app` 运行 fmt、离线锁定的严格 clippy 和单线程测试。按 [HTTPS 说明](../../tools/player-https-test/README.md) 构建真实服务并显式运行两组 ignored 跨进程测试。运行前端 Node 回归、`pnpm exec tsc --noEmit` 和独立 Vite 构建。报告文件清单、复现步骤、通过与忽略数、限制及关闭方法。

限本机一次性合成数据，禁止读取真实服务器、真实凭据、`docs/test-server.md` 和 `src/assets/wallpapers/source/`。不开 GUI、游戏、安装器或 Computer Use，不弹窗，不关闭用户进程，仅回收自身夹具。不要暂存、提交、推送、切换分支、重置、清理工作树、打标签或发布。总工程师统一整合。
