# MS-P2D · ServiceLink 原生只读客户端核心

你负责 Moss Service 和 ServiceLink 之间的客户端协议层。先核对工作树和 `0f73988`、`1ac90ce`、`dfc1c92`。直接开发，不重复派发。先读 [P2T 约定](../../tools/mossctl/README.md#ssh-read)、[服务端状态机](../../tools/mossctl/src/auth/live.rs)、[设备参考实现](../../tools/mossctl/deploy/read-device.pl)、[传输验收](../../tools/mossctl/deploy/test-transport.sh) 与 [前端边界](../../apps/servicelink/README.md)。

## 交付范围

新增独立 Rust 库 `crates/servicelink-core/`，供后续 ServiceLink 原生端使用。只做已有 P2T 设备侧单实例只读状态机和测试适配器。本轮不启用真实主机连接、系统凭据库、正式 SSH 进程、Tauri IPC 或 WebView 接口。SSH 接入、密钥保管与桌面打包由总工程师分阶段验收。

1. 固定设备、服务、配对主体、可信 SSH 主机指纹、传输 UID、实例、读取范围和时限。通过独立接口接收已核验的传输上下文与设备签名器，主机身份必须来自受信传输层，不能从对端帧自行建立信任。实现可取消、有界、超时的逐帧读写与状态转换。测试签名器仅用合成临时密钥，包装类型不可调试、序列化或经 UI 导出私钥。不得增加持久密钥、远程 shell、通用命令或任意内容签名入口。
2. 按服务端定义核对全部挑战字段、顺序、长度、用途、身份、目标、授权和时限。只有核验通过的本次申请能触发一次设备签名。独立服主批准后才能查询。实际授权必须取请求与批准的交集，拒绝意外扩大权限或切换目标。每次只允许一个在途请求，核对序号、响应类型及关联目标。超时、撤权、拒绝、过期、畸形帧、断连和切换目标时立即结束，旧响应不可写回。重连须重新证明和审批。
3. UI 只接收脱敏业务结果。区分缺失、不可达与零值，区分游戏协议探测延迟和 SSH 耗时。事件仅展示类型和级别，不虚构时间戳或原始日志。不得交付原始挑战、签名、密钥、会话凭据或任意日志。不得接入 P1 Agent、服主审批、P2C 写申请、演练或执行功能。
4. 写独立的进程内测试和一次性 Linux 隔离联调入口，使用已有 P2T 服务端及合成身份，至少让 Rust 客户端与真正的协议处理端完成一轮申请、独立核准、状态、事件、撤权。可扩展 `tools/mossctl/deploy/` 下独立测试文件，保留现有脚本原样。禁止更改协议来迁就客户端。Linux 不具备所需权限时提供可执行脚本和限制说明，禁止降级到宿主。真实 OpenSSH 与宿主联调留给总工程师。
5. 覆盖错误绑定不调用签名、无授权不派发、只监控权限、过期与回拨、断连后迟到响应、序号错误、超限与未知字段、撤权、取消和重连。提供接口示例、风险和下一步接入说明，标出模拟和真实处理端的差异。

## 协作和验收

只改新 crate、根 `Cargo.toml` 的成员行、必要的 `Cargo.lock` 最小新增记录，以及 `tools/mossctl/deploy/test-link-*`。沿用锁中已有工具和依赖。新增库不依赖管理服务二进制、执行器、系统 root 权限或 Launcher。禁止修改其他包版本、现有服务器实现、前端、旧面板、共享协议及工作流。并行 Agent 负责玩家 HTTPS，不碰相关文件。

```powershell
$env:CARGO_TARGET_DIR = "target/service-agent"
cargo fmt -p servicelink-core -- --check
cargo clippy --offline --locked -p servicelink-core --all-targets -- -D warnings
cargo test --offline --locked -p servicelink-core -- --test-threads=1
cargo test --offline --locked -p mossctl -- --test-threads=1
```

若工具链已有 Linux musl，补编译和 clippy。列出所有文件、复现命令、测试通过与忽略数、未验项及临时资源清理证明。禁止真实服务器、个人密钥、`docs/test-server.md`、`src/assets/wallpapers/source/`、GUI、游戏、Computer Use、弹窗、安装、系统 SSH 变更、终止用户进程或全仓并行测试。不要暂存、提交、推送、切换、重置、清理、打标签或发布。
