# V2 第一阶段任务与验收记录

以下为历史任务说明。A 至 D 的基础实现已合入工作区，当前能力和未完成项以[协议概览](README.md)为准。

[项目范围](README.md) · [身份策略](v2.md) · [内容规范](content.md)

**单个 Agent** 可直接复制下面的合并指令，前提是 Agent 能读取本仓库当前工作区，包含未提交的文档和代码。只给它旧提交将缺少只读快照接口和派工单。

```text
在 Mossbridge 当前工作区打开 docs/protocol/tasks.md。先阅读 docs/protocol/README.md、v2.md 和 content.md（后三份均在 docs/protocol/）。严格按 tasks.md 的 A、B、C、D 顺序，逐单执行对应代码块的全部要求。每单先核对允许修改的文件与前置接口，完成实现、正反例测试与该单验证，再开始下一单。单项阻塞时写下原因，继续不依赖它的任务。禁止自行扩展为联网认证、写入游戏目录、真实文件上传、部署或 UI 改造。不要创建其他代理、不要提交。最后运行 cargo fmt --all -- --check、cargo test --workspace --locked --offline、cargo clippy --workspace --locked --offline --all-targets -- -D warnings 和 git diff --check。分 A/B/C/D 报告实际修改、验证结果、未通过项及后续依赖。未运行的测试不得声称通过。
```

**多个 Agent** 可将 A、B、C 三个代码块分别复制给三个 Agent。它们各自独占不同 crate 的模块声明。等三单结束后再发 D，避免更新锁文件与其他人的 `--locked` 构建相互影响。若同时有其他人改目标文件，应先协调相应文件的编辑权。

| 单号 | 验收结果 | 此轮不开放的能力 |
|---|---|---|
| A | 同一邀请只能兑换一次，成员资格按主体撤销 | 真实注册和凭证签发 |
| B | 有界且类型明确的封面与公告元数据 | 服务端私有路由、客户端渲染 |
| C | 用户看到的文本就是单次授权交出的内容 | 文件采集、自动上传 |
| D | CLI 离线查看指定发布的文件变化 | 联网拉取、应用及回滚 |

## A　一次性邀请与成员资格

```text
任务 A　一次性邀请与成员资格

开工前先读 docs/protocol/README.md 并检查 git status --short 和目标文件当前内容。只做本单，保留他人已有改动。若已有部分实现先核对并补缺，不重复建模块。禁止改 UI、V1 行为、工作区版本或本单外的文件。禁止全局格式化、重置、提交、推送、部署或访问任何真实服务器、凭据与玩家数据。仅使用临时目录与合成数据。若必要接口缺失或同一文件发生冲突，保留已完成部分并指出具体阻塞，不能通过跳过校验、吞错、伪造成功或删测试绕过。仅格式化本单代码。最终用中文报告改动路径、实际执行的命令与结果、未完成项和接入限制。

实现 Mossbridge V2 的邀请兑换领域逻辑。先读 docs/protocol/v2.md 第 2、3 节、crates/server-core/src/admission.rs 和 crates/mossbridge-protocol/src/v2.rs。当前服务端只公开发现，保持 capabilities=[]。

仅允许修改 crates/server-core/src/lib.rs（只加 pub mod invitations;）、新建 crates/server-core/src/invitations.rs 和 crates/server-core/tests/invitations.rs。使用已有依赖。禁止碰 V1 accounts、HTTP、CLI、数据库、桥接和客户端。不要实现密码算法、随机数、持久化或令牌签发。

1. 新增按 serverId 隔离的 InvitationLedger，所有字段私有。分别定义邀请记录、成员资格、已验证的兑换上下文和有类型的错误。传入稳定 accountId、IdentityKind、整型 Unix 秒和不含原始秘密的 inviteId。用共享 UUID 校验。输入只能由将来的可信验证层构造，不派生 Deserialize，不把拿到 inviteId 当作验证。明确标注内存模型不能直接作为生产凭证或跨进程存储。
2. 签发时拒绝重复 ID、过期、无效绑定。支持限定身份分支与可选指定主体。兑换只能给同服、同分支且主体匹配的已核验账户。拒绝游客、证明失败、封禁、保留名冲突和策略不允许邀请的情况。用已有 admission::decide 复核拟授予资格后的策略，不能改 decide 或接受客户端布尔输入。now >= expiresAt 即失效。
3. 在一次独占可变操作里先验证再同时写入已用状态与成员资格。失败不得吞码或残留成员。邀请过期不撤销已经获得的成员资格。撤销未用码与撤销成员分开实现。重发使用新 ID，已使用或已撤销的旧码不能复活。改名不影响资格，跨服同名不继承。对同一主体已有效的资格拒绝重复兑换并保留新码。
4. 测试有效兑换、到期边界、跨服、错误分支、主体错误、禁用策略、封禁、游客、重复签发、重复消费、失败后正确重试、撤销两种状态与重发。用 Barrier 和共享互斥容器让两个线程争用同一码，断言只有一个成功。明确这没有证明数据库事务性。
5. 运行 cargo test --locked --offline -p mossbridge-server-core 和 cargo clippy --locked --offline -p mossbridge-server-core --all-targets -- -D warnings。报告公开 API、状态转换表和后续需要的持久化原子边界。
```

## B　私有封面与公告的数据协议

```text
任务 B　私有封面与公告的数据协议

开工前先读 docs/protocol/README.md 并检查 git status --short 和目标文件当前内容。只做本单，保留他人已有改动。若已有部分实现先核对并补缺，不重复建模块。禁止改 UI、V1 行为、工作区版本或本单外的文件。禁止全局格式化、重置、提交、推送、部署或访问任何真实服务器、凭据与玩家数据。仅使用临时目录与合成数据。若必要接口缺失或同一文件发生冲突，保留已完成部分并指出具体阻塞，不能通过跳过校验、吞错、伪造成功或删测试绕过。仅格式化本单代码。最终用中文报告改动路径、实际执行的命令与结果、未完成项和接入限制。

实现 Mossbridge V2 展示元数据的纯 Rust 契约。先读 docs/protocol/content.md 第 1、4 节和 crates/mossbridge-protocol/src/v2.rs、src/v2/release.rs（后者相对该 crate）。当前 /v1/home 是公开 HTML，保持原样。

仅允许修改 crates/mossbridge-protocol/src/v2.rs（只加 pub mod presentation;）、新建 crates/mossbridge-protocol/src/v2/presentation.rs、crates/mossbridge-protocol/tests/presentation_v2.rs、crates/mossbridge-protocol/tests/fixtures/v2/presentation.json。禁止改服务端、客户端、HTML、UI、Cargo 配置或其他协议。禁止把 presentation 加到现有发现响应。不联网，不解码图片。

1. 提供 Presentation、ImageRef、Announcement 和 parse_presentation(&[u8])。JSON 字段与 content.md 完全一致。根、图片、公告逐层只接受具名对象，拒绝未知字段、重复已知字段、位置数组和尾随 JSON。复用 read_object、valid_identifier、lower_hex 等已有私有辅助函数。可选字段仅省略表示无值，拒绝显式 null。输入超过 65536 字节先失败。提供 validate() 供发布端复用。
2. displayName 与发现名称同规则。icon、cover 仅允许 image/png 或 image/jpeg、64 位小写 SHA-256 与有界正整数 size、width、height，按文档分别验证上限。禁止 URL、路径、SVG、命令和 HTML 内容字段。不要增加未经约定的图片类型或字段。
3. announcements 必填，不超过 20 条。id 唯一，revision 为正整数，时间为非负 Unix 秒，若提供 expiresAt 必须大于 publishedAt。标题和正文按 UTF-8 字节上限。拒绝全空白和控制符，正文只额外允许 LF。正文作为普通文本保留，绝不解析 HTML。提供按外部 now 判断是否可见的方法，起点包含、终点不包含，保持服务端顺序。
4. 正例 fixture 可回环序列化。负例至少覆盖每一个边界、重复 ID、中文多字节超限、错误字段、数组冒充对象、时间边界、不允许的 MIME、越界尺寸和未知 URL。空公告数组应当是有效正例。区分元数据验证与尚未实现的真实图像完整性验证。
5. 运行 cargo test --locked --offline -p mossbridge-protocol 和 cargo clippy --locked --offline -p mossbridge-protocol --all-targets -- -D warnings。报告接口、样例和未覆盖的解码边界。
```

## C　诊断预览与单次授权

```text
任务 C　诊断预览与单次授权

开工前先读 docs/protocol/README.md 并检查 git status --short 和目标文件当前内容。只做本单，保留他人已有改动。若已有部分实现先核对并补缺，不重复建模块。禁止改 UI、V1 行为、工作区版本或本单外的文件。禁止全局格式化、重置、提交、推送、部署或访问任何真实服务器、凭据与玩家数据。仅使用临时目录与合成数据。若必要接口缺失或同一文件发生冲突，保留已完成部分并指出具体阻塞，不能通过跳过校验、吞错、伪造成功或删测试绕过。仅格式化本单代码。最终用中文报告改动路径、实际执行的命令与结果、未完成项和接入限制。

只做 Mossbridge 启动器本地诊断预览与一次性授权。先读 docs/protocol/content.md 第 5 节和 docs/protocol/v2.md 的来源与身份约束。严禁扫描真实文件、读环境变量、读账户、发网络请求、写日志正文或接入 UI。输入仅来自调用者传入的内存字节与可信上下文，测试使用合成样本。

仅允许修改 crates/launcher-core/src/lib.rs（只加 pub mod diagnostic_preview;）、新建 crates/launcher-core/src/diagnostic_preview.rs 与 crates/launcher-core/tests/diagnostic_preview.rs。禁止改其他文件、添加依赖、引入全局状态、改登录逻辑或开放上传接口。

1. 定义本地 Request、Context、Preview、ApprovedReport 类型。Request 只含文档字段，kind 仅 crash_report 或 launcher_log_excerpt。不要实现网络反序列化。Context 由本机提供，含已确认规范化 origin、serverId、subjectId、instanceId。拒绝空身份、无效 serverId、非法有效期和保留期。外部注入 now。输入、输出大小及超时按文档处理，超限直接拒绝，不截断后放行。
2. 只接受有效 UTF-8 文本，拒绝 NUL、二进制、危险控制字符。采用保守的行白名单生成诊断摘要，例如单独的异常类名、安全格式的版本号和堆栈帧。过滤聊天、令牌、URL、整段 JVM 参数、路径、用户名、邮件、IP 等。不能安全识别的行直接丢弃。严禁在错误、Debug 或 Display 中泄露任何原始数据。无可预览内容时返回明确错误。
3. 客户端可查看目的地、用途、期限、全部脱敏文本、字节数和 SHA-256。确认动作需显式传入用户核对时的摘要与上下文。Preview 和 ApprovedReport 的字段私有，不派生 Clone、Copy、Serialize、Deserialize。确认消费 Preview，最终提取消费 ApprovedReport，两个步骤都复核 context、请求、摘要和有效期。取消直接丢弃。只交出同一不可变快照，禁止重新读取源输入或根据服务器要求自动批准。说明单次消费仅约束本地对象，不能替代服务端防重。
4. 测试合成敏感行、多行混入、非法编码、大小边界、全被过滤、过期、跨主体、跨实例、跨来源、错误摘要、取消、修改原缓冲区后快照不变、授权输出逐字节等于预览。验证错误和调试信息不含样本秘密。
5. 运行 cargo test --locked --offline -p launcher-core --test diagnostic_preview 及 cargo clippy --locked --offline -p launcher-core --test diagnostic_preview -- -D warnings。报告保留和移除的行规则、可能遗漏和未实现的文件选择、用户界面、传输。
```

## D　本地发布预览 CLI

```text
任务 D　本地发布预览 CLI

开工前先读 docs/protocol/README.md 并检查 git status --short 和目标文件当前内容。只做本单，保留他人已有改动。若已有部分实现先核对并补缺，不重复建模块。禁止改 UI、V1 行为、工作区版本或本单外的文件。禁止全局格式化、重置、提交、推送、部署或访问任何真实服务器、凭据与玩家数据。仅使用临时目录与合成数据。若必要接口缺失或同一文件发生冲突，保留已完成部分并指出具体阻塞，不能通过跳过校验、吞错、伪造成功或删测试绕过。仅格式化本单代码。最终用中文报告改动路径、实际执行的命令与结果、未完成项和接入限制。

实现一个只读 CLI 命令，复用已经完成的 V2 发布计划。先读 docs/protocol/content.md 第 2 节、crates/launcher-core/src/server_release.rs、ownership.rs 的 ManagedFileStore::snapshot、tools/launcher-cli/src/main.rs 中的 server_discover 和 JSON 错误处理。确认 snapshot 已存在，若不存在只报告缺少该前置接口，禁止改用 load 或 load_or_recover。

仅允许修改 tools/launcher-cli/src/main.rs（只改 server 子命令分发、帮助、必要模块导入）、新增 tools/launcher-cli/src/release_plan.rs 与 tools/launcher-cli/tests/release_plan.rs。可在 tools/launcher-cli/Cargo.toml 添加指向 ../../crates/mossbridge-protocol 的路径依赖，Cargo.lock 只允许 launcher-cli 增加该依赖，不升级或重排其他包。禁止改 core、网络、V1、UI、现有信号处理和其他命令。此任务独占 Cargo.lock。

1. 语法固定为 launcher-cli server release-plan --manifest <local-file> --root <game-dir> --expect-server-id <uuid> --channel <channel> --revision <sha256> [--json]。全部必需项恰好一次，拒绝未知参数、多余位置参数、缺值、空串、重复项及 URL。只读本地普通文件和明确目标目录，不创建不存在的目录，不跟随链接或重解析点，不把相对路径默认指向实际游戏根。拒绝网络共享路径。先校验来源参数和路径再读。
2. 清单直接读原始字节，通过 Read::take(MAX_RELEASE_BYTES + 1) 防超限，不重排 JSON。构造 ReleaseRef 并校验，读取 ManagedFileStore::snapshot，调用 launcher_core::server_release::plan_server_release，不自行复制算法。服务 ID 和摘要必须由用户显式给出，不能从清单自填。该命令只验证给定的本地材料，不宣称完成了在线信任或会话验证。
3. 成功 JSON 为 {ok:true,result:{owner,channel,revision,hasChanges,needsReview,counts}}，counts 包含 added、changed、deleted、userModified、extra、conflict、unchanged。沿用已有 CLI JSON 失败格式，非零退出。冲突属于成功生成预览，needsReview=true。文本模式简述操作，明确无写入。避免输出完整本地路径和清单正文。
4. 集成测试调用真实命令。覆盖初装、仅删除、受保护文件、跨 owner、摘要错、ID 错、渠道错、额外换行、文件过大、参数重复、损坏和旧格式 sidecar。对比前后文件树及原始字节确保无写入、无备份、无迁移、无实例创建。不要引入真实网络测试。
5. 如需更新锁文件先 cargo check --offline -p launcher-cli 并检查 git diff -- Cargo.lock。运行 cargo test --locked --offline -p launcher-cli 和 cargo clippy --locked --offline -p launcher-cli --all-targets -- -D warnings。提供一条可复现示例及 JSON 样例。
```

## 合并验收

把每单的工作区文件与代码白名单逐项比较。对未跟踪的新文件单独核对，`git diff` 默认不会列出它们。运行合并指令末尾的四条检查，并重跑[双端最小验证](README.md)。现有服务必须继续返回 `capabilities: []`。普通实例启动、V1 主页和旧账户入口不应依赖任一新模块。

下一批先由维护者复核 A 的事务模型，再设计持久化、会话撤销、正版验证器和游戏桥接。上述四单不得单独宣称完成 V2 账户登录、更新分发或诊断上传。
