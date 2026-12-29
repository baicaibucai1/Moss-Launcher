# ML-L5 至 ML-L7 本机 HTTPS 验收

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

- Rust 测试负责创建临时目录、启动真实玩家服务及 TLS 夹具，并通过 Tauri 测试运行时调用发现、记住来源、游客会话、公告读取、实例选择和发布预览命令。七个 HTTPS 和四个 HTTP 跨进程用例默认忽略，需分别执行上面的命令。
- 每个监听生成独立的一日临时 CA、另一未知 CA 以及正常、未知签发者、SAN 错误三张叶证书。正常证书匹配 127.0.0.1，错误 SAN 指向 127.0.0.2，全部连接只发往 127.0.0.1。客户端按 HTTPS 来源精确选用独立根证书，不导入系统证书库。普通发现客户端仍会拒绝该证书。
- 夹具仅通过父子进程管道接收测试模式并返回聚合计数。TLS 监听使用随机端口，校验 Host 后重建固定后端请求，仅允许 GET /v2/server、POST /v2/sessions、DELETE /v2/sessions/current、GET /v2/presentation、GET /v2/channels/{channel} 和 GET /v2/releases/{revision}。新增的两个路径必须完整匹配渠道名或 64 位小写十六进制摘要。内部 HTTP 只到该测试启动的 127.0.0.1 固定端口。第二个随机端口仅用于观察是否错误跟随 307，不能转发请求。
- 负向测试核对本机 TLS 错误类别及连接数、HTTP 数、POST、DELETE、公告、渠道及清单 GET 和 Bearer 数。还会在重新发现后切换证书，验证私有请求本身也执行校验。应用层拒绝使用合成受限名和真实 403。不同操作系统的 TLS 错误映射可能不同，无法识别的错误会使测试失败。
- 进程由测试守卫回收，OpenSSL 子命令和启动握手分别限制为 8 秒，IPC 工作段限制为 30 秒，TLS 夹具另有 90 秒上限。临时密钥、合成策略和实例数据随临时目录回收。不要单独运行夹具或将其接入部署、浏览器、转发服务或真实账户。

本验收只验证本机 TLS 及玩家协议。正式客户端继续要求 HTTPS，普通玩家服务保持实验关闭。


## ML-L6 合成公告

运行上面的 HTTPS 测试即可。新增用例自动在隔离临时目录启用公告，校验真实进程返回的私有缓存头、可见时间和纯文本投影，并比较临时实例、V1 占位文件和合成策略的前后快照。默认策略登录不授予任何 scope，调用公告命令时夹具计数须完全不变。

仅在回环实验中，合成目录可使用以下两个固定文件。guest-policy.json 的 serverId 须与实验服务一致，原有策略上限仍为 16 KiB。

~~~json
{"serverId":"7ce348fb-b8b9-4253-9e37-7a54f52f9130","reservedNames":["Registered"],"restrictedNames":["Blocked"],"ttlSeconds":600,"presentation":true}
~~~

presentation.json 使用共享展示协议，原始和编码后的 JSON 均不得超过 64 KiB。

~~~json
{"displayName":"Synthetic Hub","announcements":[{"id":"welcome","revision":1,"title":"欢迎","body":"这是一条合成公告。","publishedAt":1}]}
~~~

实验服务启动时校验两个文件。授权会话只获得 `presentation:read`，只有主动读取才请求公告。夹具只允许无正文、带会话认证的固定公告 GET，成功响应必须带 `Cache-Control: private, no-store`。策略变化会使当前配置不可用。

测试结束后夹具自动退出。要关闭合成公告，在实验进程停止后移除 guest-policy.json 的 presentation 字段和同目录的 presentation.json，再重新启动实验。完全关闭游客实验时不传 `--experimental-guest-sessions`。常规玩家服务无需改动。

## ML-L7 合成渠道与只读预览

运行上面的两组跨进程测试。测试会创建临时服务、策略、存档、配置和归属记录，无需准备真实实例或证书。HTTP 直接核对清单字节和可见范围，HTTPS 使用临时 CA 和实际证书校验，覆盖 Tauri 命令、跨渠道拒绝、无授权零请求、私有缓存头、清单被改写、超限、重定向、发布切换、并发、取消、撤销、401 和 403。错误响应和延迟由 TLS 夹具模拟。测试比较前后目录和文件内容，夹具不提供对象路由。

仅在一次性回环实验中，guest-policy.json 可使用以下配置。公告开关与发布授权相互独立。

~~~json
{
  "serverId": "7ce348fb-b8b9-4253-9e37-7a54f52f9130",
  "reservedNames": ["Registered"],
  "restrictedNames": ["Blocked"],
  "ttlSeconds": 600,
  "releases": [
    {"channel": "stable", "guestVisible": true, "maintenance": true},
    {"channel": "beta", "guestVisible": false, "maintenance": false}
  ]
}
~~~

按数组顺序，第一项只读同目录的 release.json，第二项只读 release-alt.json，最多两个不同渠道。每项都要有对应的 V2 清单，serverId 和 channel 必须匹配。例如第一项可用下列清单，第二项将 channel 改为 beta。

~~~json
{"protocolVersion":2,"serverId":"7ce348fb-b8b9-4253-9e37-7a54f52f9130","channel":"stable","packVersion":"Spring","minecraft":"1.21.1","files":[]}
~~~

服务按原始字节计算 revision，每份清单最多 2 MiB。启动、发现和登录均检查全部配置。至少一个渠道对游客可见时才声明 releases 并授予 release:read。策略变更需要重启实验进程。不可见渠道、未知渠道和失效引用均返回 404。只有 active 和 maintenance 来自样例，staged、running 和 observedAt 均为 null。

Launcher 需要已确认的 HTTPS 来源和本次登录的发布权限。玩家填写服主提供的渠道名、选择本地实例，再点击「预览服务器更新」。当前没有渠道列表接口。客户端把渠道响应限制为 16 KiB，只展示目标版本、维护状态和差异摘要，最多列出 500 项差异。交付前重新检查 active，变化时丢弃结果。预览不下载对象、不应用更新、不记录已安装版本。

关闭发布实验时，在实验进程退出后移除合成策略的 releases 字段及其固定清单，再按原实验参数启动。完全关闭实验时省略 `--experimental-guest-sessions`。正式服务和系统信任库无需修改。