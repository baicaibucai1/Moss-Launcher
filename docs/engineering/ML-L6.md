# ML-L6 · 登录后查看服务器公告

你负责 Moss Launcher 和玩家服务。先核对 main、工作区以及 `81be6e2` 已在历史中。直接开发，不再委派。先读 [内容协议](../protocol/content.md)、[展示校验](../../crates/mossbridge-protocol/src/v2/presentation.rs)、[隔离玩家服务](../../tools/server-cli/src/serve/guest.rs)、[会话处理](../../src-tauri/src/guest_sessions.rs) 和 [本机 HTTPS 验收](../../tools/player-https-test/README.md)。

## 交付

打通一条有明确只读权限的玩家内容链路。已确认来源的用户显式登录后，可在游客会话面板主动查看服务器名称和纯文本公告。没有公告或读取失败时仍可使用普通实例。

1. 在现有回环实验服务的合成策略内引入可选的展示数据，默认关闭。仅当策略允许且数据通过协议校验时声明 `presentation`，为对应短期游客会话明确签发 `presentation:read`。原有 L4/L5 默认权限保持空。不得让客户端自报权限，禁止把游客状态、展示权限用于管理、下载或入服。
2. 只实现 `GET /v2/presentation`。严格复核当前会话、期限、来源策略、scope 和资源归属。无权限、注销、重启、过期和策略变更必须拒绝。按协议限制 64 KiB，返回私有禁止缓存的 JSON，拒绝其他请求方法和不规范输入。扩展测试 TLS 夹具时仅增加此固定请求，保留原有约束。使用合成内容，不读游戏目录或 V1 账户。
3. Launcher 在 Rust 内保存获准范围。读取前重新确认来源、ID 和能力，在交付前复核当前会话与目标，避免切换、撤销和注销后的迟到数据。只回传经过校验的文本和必要状态。React 使用纯文本，不解析远端 HTML，不载入图片或 URL，不持久化私有内容。用户未授权前不得自动请求，缺少能力或权限时零请求。明确区分无公告、未授权和网络失败。
4. 保留真实 HTTP、HTTPS 与证书负向回归，增加带权限的真实进程 HTTPS 用例和无权限零请求证明。覆盖过期、注销、错误身份、撤销并发、超限或无效正文、重定向、文本安全、无凭据输出及不改实例。不得放宽正常客户端 TLS 校验或给常规玩家服务启用实验。

## 验收范围

仅改 `tools/server-cli/src/serve/guest*`、`tools/player-https-test/`、`src-tauri/src/guest_sessions*`、必要的 Tauri 命令注册、`src/api.ts`、现有游客会话组件和对应前端测试与样式。复用已有协议、依赖和 UI 入口。其他 Agent 独占根清单和锁。禁止改共享协议、工作流、管理端、ServiceLink 或版本。如有协议缺口，说明影响，不自行扩权。

按包单线程运行 fmt、clippy（`--offline --locked --all-targets -- -D warnings`）和单测。按 ML-L5 说明构建实际服务进程，显式运行两组 ignored 跨进程测试。补前端 Node 回归、类型检查和独立 Vite 构建。交付文件清单、复现命令、统计、未覆盖场景和关闭方法。

仅本地隔离回环，不访问真实服务、用户数据、`docs/test-server.md` 或 `src/assets/wallpapers/source/`。不启动 GUI、游戏、安装器或 Computer Use，不弹窗，不终止用户进程。只清理自己启动的夹具。不暂存、提交、推送、切换、重置、清理、改版本或发布。由总工程师统一验收。
