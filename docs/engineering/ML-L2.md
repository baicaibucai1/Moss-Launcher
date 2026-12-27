# ML-L2 · Launcher 的玩家来源确认与离线预览

你是 Moss Launcher 客户端开发 Agent。直接在当前共享仓库实现、测试并交付本任务，不再分派。总工程师负责合并、提交、推送和联调。先核对 `git status -sb`、最近提交与自己的路径差异，确认当前分支包含 ML-L1（`65b1362`）。保留他人改动。遇到同文件冲突，先完成独立部分并报告冲突。

## 交付目标

玩家能主动检测服务、确认并保存该来源，下次打开仍识别它。身份变化时必须停下，用户可以撤销。玩家能用独立取得的信息预览一份本地发布清单的差异。两个功能都不得触发同步、登录或游戏启动。

先读 [协议](../protocol/v2.md)、[发布规则](../protocol/content.md)、[发现实现](../../crates/launcher-core/src/server_discovery.rs)、[桌面命令](../../src-tauri/src/server_discovery.rs)、[请求状态](../../src/lib/serverDiscoveryRequest.ts)、[计划器](../../crates/launcher-core/src/server_release.rs) 和 [CLI 参照](../../tools/launcher-cli/src/release_plan.rs)。复用 Rust 校验与已有文件保护机制。先核对真实的描述字段，公开发现没有证明某个渠道或版本可用。

## 实施顺序

1. **保存来源**　沿用手动检测。成功后单独展示规范化来源、名称、完整 `serverId`、游戏地址与能力。用户明确点击并确认“记住来源”才写入 Launcher 自己的独立本地记录。由 Rust 按现有规则校验原始输入、规范化来源并把确认关联到最近一次有效检测。不要仅凭前端传入的 ID 或显示名写入。保存前重新检测并校验预期 ID，或使用有期限、单次使用、受后端约束的检测结果。取消、迟到响应、重复确认和窗口切换都不能错写。
2. **重新检测与撤销**　同一来源重启后使用已存 ID 作为预期值，不因前端漏传而失效。不同端口、协议或主机互不继承，即便 UUID 相同。处理默认端口、大小写和结尾斜线，不放宽原来的路径与 HTTPS 规则。错配时保持旧记录，给出复核指引。更换身份须先明确撤销，再重新检测与确认。撤销只移除来源记录。存储采用现有原子写入与互斥机制，损坏时告警并保护原件。禁止静默重建、保存凭据或写入游戏目录。
3. **只读预览**　优先复用现有实例选择和文件选择。Rust 由可信实例 ID 解析根目录，禁止前端传任意目录。用户独立提供本地清单、渠道和预期 revision，配合已确认来源的 ID 调用 `ReleaseRef`、`ManagedFileStore::snapshot` 和 `plan_server_release`。清单自身的摘要、渠道或 ID 不得给自己背书。拒绝网络共享、符号链接、重解析点、越界和过大输入。显示来源、渠道、摘要、新增、变化、删除、玩家修改、冲突和需复核项。明确标注“本地预览，未验证远程发布”。无独立预期值就禁用并解释，不猜测接口或默认渠道。
4. **兼容**　来源记录仅代表玩家记住了 `origin + serverId`。没有来自可信发布入口的渠道时，不建正式 `origin + serverId + channel` 订阅。保留普通实例、V1 账号和整合包流程，检测失败不自动降级。不得认领文件、写入实例、改变自动加入或删除旧数据。只读预览不得修复或迁移归属文件。

## 文件与协作边界

- 可改 `crates/launcher-core/src/`、`src-tauri/src/` 的相关模块及必要注册、`src/` 中对应 API、组件、状态与样式、`tools/ui/` 和 Launcher 相关测试。只改相关行。不要编辑共享协议、Cargo 清单和锁文件、`tools/mossctl/`、玩家服务、旧面板、工作流或本任务书。复用现有依赖。
- 不读取 `docs/test-server.md`，不进入 `src/assets/wallpapers/source/`。只用临时目录与有超时的回环模拟，不连测试服或外部服务，不读真实玩家数据。不运行 GUI、游戏、安装器或 Computer Use，不关闭用户进程。
- 不执行 Git 暂存、提交、推送、切分支、重置、清理、打标签、发布或版本调整。不要全仓格式化，不运行并行 workspace 测试。

## 必过验收与交付

- 自动化覆盖首次取消与确认、进程重开后匹配与错配、同 ID 跨来源、错误地址、撤销再确认、损坏文件、并发确认和过期响应。覆盖本地清单的正确与错误摘要、错渠道、错 ID、恶意路径、玩家修改和冲突。比较预览前后实例目录及归属文件，保证零写入。证明检测不会携带玩家凭据或调用 V1。
- 执行 `cargo fmt --check -p launcher-core -p mossbridge-app`。依次执行 `cargo test --offline --locked -p launcher-core -- --test-threads=1` 和 `cargo test --offline --locked -p mossbridge-app -- --test-threads=1`。前端执行 `node --experimental-strip-types --test tools/ui/server-discovery.test.mjs` 及新增测试、`pnpm exec tsc --noEmit`、`pnpm exec vite build --outDir target/launcher-l2-ui`。若环境阻塞，报告具体命令和剩余验证，不跳过失败用例来宣称通过。
- 最后给总工程师列出修改文件、持久化位置与格式、Tauri 入参和返回值、复现步骤、各测试通过/失败/忽略数、未验证内容与回退方法。明确区分已记住来源、离线预览、正式订阅三种状态。
