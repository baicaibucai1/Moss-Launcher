# ML-L5 · 在本机 HTTPS 上验收玩家会话

你负责 Moss Launcher 与玩家服务。先确认分支、工作树和 `2feaee3` 已在历史中。直接开发，不重复派发。先读 [游客会话约定](../protocol/v2.md#41-游客会话联调约定)、[已有跨进程测试](../../src-tauri/src/guest_sessions/tests/real_service.rs)、[会话传输](../../src-tauri/src/guest_sessions/transport.rs) 和 [实验服务](../../tools/server-cli/src/serve/guest.rs)。

## 目标

保留 L4 的 HTTP 隔离回归。新增一套可重复、显式运行的 HTTPS 跨进程验收，跑通真实证书校验、来源确认、游客登录、注销和重登。所有流量仅在本机回环，合成身份、随机端口和临时目录。正式服务仍关闭游客实验。不要部署或打开任何公网入口。

1. 可用已安装的 OpenSSL 和标准库实现测试专用的本机 TLS 终结器。每次生成独立临时 CA 和带正确 SAN 的叶证书。禁止导入系统信任库，禁止关闭证书或主机名校验。临时信任仅在测试编译、仅在该测试的请求客户端内生效。发现、登录与注销使用同一受限信任配置。不得为正式客户端引入新的信任来源、代理、重试或明文降级。
2. 终结器固定转发到测试启动的唯一回环服务，只允许现有发现和游客路径、必要方法及严格受限的请求。后端要求精确 Host，须明确核验前端 authority 后按内部固定地址重建 Host。禁止通用代理、跨源转发、真实账户、浏览器请求、公开监听、修改 L4 普通监听或弱化任何生产检查。正文、请求头、凭据、证书私钥不写日志。
3. 通过已有 Tauri 测试运行时走发现、显式确认、登录和注销。覆盖未知 CA、SAN 不符、来源身份变化、跨来源和重定向，校验失败不得向错误来源送出私有请求。使用脱敏计数验证。区分证书校验失败和应用拒绝，不能仅断言某处有错。必须验证凭据不会交给 WebView，V1 及实例数据不变。
4. 仅允许测试使用合成凭证。所有子进程无窗口、硬超时，失败与成功均回收本测试创建的进程、临时材料和监听。缺依赖应明确失败或显式标记未验收，不静默跳过。不要修改全局环境配置。

## 文件与验收

只改 `src-tauri/src/guest_sessions*`、`src-tauri/src/server_discovery.rs`、`src-tauri/src/server_sources*`、`crates/launcher-core/src/server_discovery.rs` 与独立的 `tools/player-https-test/` 夹具及说明。尽量只增测试代码。另一个 Agent 独占根 Cargo 清单和锁，禁止修改这些文件以及 Service、ServiceLink、协议和工作流。遇到生产改动必要性先说明证据与备选方案，保留现有安全限制。

从仓库根目录执行，额外给出你新增的精确 HTTPS 命令。

```powershell
cargo build --offline --locked -p mossbridge-server
$env:MOSS_PLAYER_SERVICE_BIN = (Resolve-Path target/debug/mossbridge-server.exe).Path
cargo test --offline --locked -p mossbridge-app --lib guest_sessions::tests::real_service:: -- --ignored --test-threads=1
node --experimental-strip-types --test tools/ui/guest-session.test.mjs tools/ui/server-discovery.test.mjs
```

每个改动包分别跑 `cargo fmt -p 包名 -- --check`、`cargo clippy --offline --locked -p 包名 --all-targets -- -D warnings`、`cargo test --offline --locked -p 包名 -- --test-threads=1`。报告修改清单、可复现命令、证书失败和正向用例结果、未验项。区分本地测试和上线能力。

仅在本机工作，不访问服务器、用户凭据、`docs/test-server.md` 或 `src/assets/wallpapers/source/`。不弹窗、不运行 GUI、游戏、安装器、Computer Use 或全仓并行测试，不终止用户进程。不暂存、提交、推送、切换、重置、清理、改版本或发布。总工程师统一验收与提交。
