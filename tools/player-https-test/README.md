# ML-L5 本机 HTTPS 验收

从仓库根目录在 PowerShell 运行。需要已缓存的 Cargo 依赖、带 ssl 的 Python 3.10+（命令名 python）和 OpenSSL 3。Windows 优先使用 Git 自带的 C:/Program Files/Git/mingw64/bin/openssl.exe，其他情况从 PATH 查找 openssl。缺依赖时显式测试失败。

~~~powershell
cargo build --offline --locked -p mossbridge-server
$env:MOSS_PLAYER_SERVICE_BIN = (Resolve-Path target/debug/mossbridge-server.exe).Path
cargo test --offline --locked -p mossbridge-app --lib guest_sessions::tests::https:: -- --ignored --test-threads=1
~~~

原有 HTTP 回归独立运行，无需 Python 和 OpenSSL。

~~~powershell
cargo test --offline --locked -p mossbridge-app --lib guest_sessions::tests::real_service:: -- --ignored --test-threads=1
~~~

## 测试范围

- Rust 测试负责创建临时目录、启动真实玩家服务及 TLS 夹具，并通过 Tauri 测试运行时调用发现、记住来源和游客会话命令。四个 HTTPS 用例默认忽略。
- 每个监听生成独立的一日临时 CA、另一未知 CA 以及正常、未知签发者、SAN 错误三张叶证书。正常证书匹配 127.0.0.1，错误 SAN 指向 127.0.0.2，全部连接只发往 127.0.0.1。客户端按 HTTPS 来源精确选用独立根证书，不导入系统证书库。普通发现客户端仍会拒绝该证书。
- 夹具仅通过父子进程管道接收测试模式并返回聚合计数。TLS 监听使用随机端口，校验 Host 后重建固定后端请求，仅允许 GET /v2/server、POST /v2/sessions 和 DELETE /v2/sessions/current。内部 HTTP 只到该测试启动的 127.0.0.1 固定端口。第二个随机端口仅用于观察是否错误跟随 307，不能转发请求。
- 负向测试核对本机 TLS 错误类别及连接数、HTTP 数、POST、DELETE 和 Bearer 数。还会在重新发现后切换证书，验证私有请求本身也执行校验。应用层拒绝使用合成受限名和真实 403。不同操作系统的 TLS 错误映射可能不同，无法识别的错误会使测试失败。
- 进程由测试守卫回收，OpenSSL 子命令和启动握手分别限制为 8 秒，IPC 工作段限制为 30 秒，TLS 夹具另有 90 秒上限。临时密钥、合成策略和实例数据随临时目录回收。不要单独运行夹具或将其接入部署、浏览器、转发服务或真实账户。

本验收只验证本机 TLS 及玩家协议。正式客户端继续要求 HTTPS，普通玩家服务保持实验关闭。
