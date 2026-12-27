# ML-L3 · Launcher 的 V2 游客会话

你是 Moss Launcher 客户端开发 Agent。直接在当前工作区开发、测试和交付，不再分派。先核对分支、工作区和最近提交，确认包含 ML-L2（`668fd4b`）。保留其他人的文件与改动。总工程师负责集成、服务器联调、Git 提交与推送。

## 本轮成果

让玩家对一个已确认且明确允许游客的来源，主动发起短时游客会话、查看状态、主动注销。使用有超时的本地回环模拟服务完成端到端验收。已有测试服只公开发现。遇到这种服务器时，展示“服务器尚未开放 V2 玩家会话”，禁止发出登录请求，保留原有 V1 操作。

先读 [协议及接口草案](../protocol/v2.md)、[已交付范围](../protocol/README.md)、[发现](../../src-tauri/src/server_discovery.rs)、[来源与撤销](../../src-tauri/src/server_sources.rs)、[前端入口](../../src/components/ServerPackConnection.tsx)。沿用现有调用分层，Rust 控制传输、身份与状态，React 负责显式选择与状态展示。

## 实现要求

1. 只对持久确认的 `origin + serverId` 提供入口。玩家确认前展示规范化来源、完整 ID、玩家名及短期会话用途。操作前 Rust 重新读取已存身份并重新发现。只接受 `sessions` 和 `admission.offline = open` 的组合。官方开放但离线要求邀请、账号名单或禁用时拒绝游客。未确认、错配、策略缺失或状态损坏均不发 POST。不可使用游戏地址构造服务请求。
2. 按协议草案实现 `POST /v2/sessions` 的 `guest` 分支和 `DELETE /v2/sessions/current`。请求只有 `method` 和 `playerName`。响应验证 `sessionToken`、`expiresAt`、`subjectId` 和 `scopes`，按 UTC Unix 秒判断到期，拒绝过期、缺字段、无效值或超限正文。注销成功要求 204。只在原来源注销时附带该会话的 Bearer 令牌。默认使用 HTTPS，仅隔离回环测试可使用 HTTP。限制响应体、总耗时、并发和重定向。服务端尚未定稿的状态码或上限写进交付说明，集中到适配层，不擅改共享协议。禁止用微软账户、V1 凭据、管理会话或设备密钥替代。
3. 令牌只在 Rust 内存中保留，按来源与 ID 隔离。不得回传到 WebView、磁盘、日志、调试输出、命令行、游戏参数或异常正文。前端只看非秘密摘要。状态区区分未登录、登录中、已登录、到期和注销失败。会话成功不授予入服、更新或下载能力。
4. 玩家注销立即清理本地权限，区分“服务器已注销”和“本机已清除，远端注销未确认”。身份变化后禁止向替换服务发送旧令牌。撤销来源、身份冲突、过期、切换作用域及重复点击不能造成串用或迟到响应复活会话。网络等待不得占用来源或会话全局锁。禁止自动走 V1、自动登录或自动进入游戏。
5. 普通本地实例、记住来源、离线预览继续独立使用。不得创建正式订阅、写入实例、发入服票据或改动玩家现有账号库。避免在原页继续堆叠大段 JSX，状态与操作集中在小组件内。

## 验收与边界

- 临时目录和随机回环端口。覆盖成功、注销、过期、断网、拒绝、无能力和能力撤销、同 ID 不同来源、来源 ID 变化、错误 MIME、超大体、重定向、并发撤销、重复请求和响应迟到。用计数器证明不满足条件时零登录请求。用虚构令牌验证序列化后的真实命令响应、错误消息和日志均无秘密。测试必须设置超时并回收模拟服务。
- 测试实际 Rust 命令逻辑及其 JSON 和前端契约，沿用 ML-L2 的回环重建状态测试。保留来源确认、撤销与预览零写入的全部回归。不得运行图形程序、游戏、Computer Use 或真实登录。
- 只改 `crates/launcher-core/`、`src-tauri/src/` 和 `src/` 中有关模块与 `tools/ui/` 测试。复用已有依赖。不改工作区清单、锁文件、共享协议、服务器、旧面板、CI 或任务书。不使用真实用户数据、测试服、`docs/test-server.md` 和 `src/assets/wallpapers/source/`。
- 运行 `cargo fmt --check -p launcher-core -p mossbridge-app`、相关包 clippy。按顺序运行 `cargo test --offline --locked -p launcher-core -- --test-threads=1` 和 `cargo test --offline --locked -p mossbridge-app -- --test-threads=1`。再跑 `node --experimental-strip-types --test tools/ui/server-discovery.test.mjs` 和新增测试、`pnpm exec tsc --noEmit`、`pnpm exec vite build --outDir target/launcher-l3-ui`。不做全仓并行测试或全仓格式化。
- 不停止用户进程，不操作 Git 暂存、提交、推送、切换、重置、清理、标签、版本或发布。交付文件清单、协议假设、错误与注销行为、回环运行结果、通过/失败/忽略数、未验证项及回退方式。明确标注模拟验证，不能宣称真实玩家服务已上线。
