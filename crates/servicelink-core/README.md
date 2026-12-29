# ServiceLink 原生只读核心

`servicelink-core` 只实现 [Moss P2T 设备协议](../../tools/mossctl/README.md#ssh-read)。一个 `Client` 占用一条已核验的连接、一个配对设备和一个实例。没有联网、进程启动、凭据存储、审批、更新、执行、Tauri 或 WebView 接口。使用库不需要 root。Linux 验收程序只作为 Cargo example 构建。

## 原生端接入约定

1. 从可信配置取得 `Target`。其中包含服务、主体、设备、两项授权修订、配对设备原始 Ed25519 公钥的 SHA-256、实例及其映射摘要、动作和 1 至 300 秒的申请上限。实例映射摘要按服务端 `policy::Instance` 紧凑序列化后取 SHA-256。当前要求通过独立可信渠道预置这些值。主机换钥、身份修订或实例配置变化后需重新核实。
2. 由原生端提供独立的 `VerifiedTransport`。它必须已经完成 SSH 主机认证和专用登录账户绑定，返回从该传输核验出的 SSH 公钥 blob 摘要与 UID。UID 只在传输层比对，不能从设备帧读取。适配器须独占、无缓存、非阻塞，空闲返回 `WouldBlock`，EOF 返回 `Ok(0)`。断线后不能自行续接。应用需信任适配器，库无法验证其声称的 SSH 握手是否真的发生。
3. `DeviceSigner` 仅接收库内部生成的 `VerifiedChallenge`，调用一次即消费。先核对签名器公钥指纹，再逐项核对 19 行挑战的用途、身份、连接和申请编号、映射、动作、时限、随机数和主机指纹。签名器须已就绪，可立即完成或失败。禁止在回调中等待网络、交互或凭据解锁。适配器不得记录原始输入、签名或私钥。
4. 由单一原生任务持有 `Client`。驱动器在就绪、定时和取消时唤醒，持续调用 `poll`，包括待审和空闲期。`poll` 每次只推进有限的 I/O，不自建线程或计时器。有剩余缓冲数据时仍要继续驱动。`Pending` 只表示服务端已验证证明，客户端停发，独立服主决定后再检查申请编号、入口、主机、实例、实际权限和截止时间。仅允许申请范围的非空子集。
5. 每条 `Delivery` 仅在当前客户端、当前请求仍有效时可用。将它留在原生端，在真正写入当前视图前调用 `accept`，按顺序同步应用 `Update`。排队时保留 `Delivery`，不要提前拆包。切换目标前，先取消并唤醒旧任务、关闭旧客户端、清除旧视图和采样，再新建客户端。取消会在下一个检查点生效，`close` 与释放对象会直接关流。没有可恢复的会话 ID。

下面的例子在收到批准后发起一次查询。`target` 和适配器均由受信的原生端提供。后续采样也要等上一次查询结束。

```rust
use servicelink_core::{Client, DeviceSigner, Error, Reads, Target, Update, VerifiedTransport};

fn open<T: VerifiedTransport, S: DeviceSigner>(transport: T, signer: S, target: Target)
    -> Result<Client<T, S>, Error>
{
    Client::new(transport, signer, target)
}

fn tick<T: VerifiedTransport, S: DeviceSigner>(client: &mut Client<T, S>, apply: impl FnOnce(Update))
    -> Result<(), Error>
{
    let Some(delivery) = client.poll()? else { return Ok(()) };
    let update = client.accept(delivery)?;
    let first = match &update {
        Update::Approved { actions, .. } => Some(*actions),
        _ => None,
    };
    apply(update);
    match first {
        Some(Reads::Monitor | Reads::Both) => client.status(),
        Some(Reads::Logs) => client.events(10),
        None => Ok(()),
    }
}
```

## 限制与失败处理

- JSONL 请求与应答分别最多 2048 和 16384 字节，含 LF。首字节后 2 秒内要收完一帧，每次写入整帧也限 2 秒。等待挑战和证明回应各限 15 秒，审批截止为申请开始后 60 秒，查询等待最多 16 秒。所有阶段受更早的有效期约束。按 Unix 时间和单调时钟共同计时，回拨即关闭。申请时间须在本次发出 `hello` 与收到挑战之间，时钟偏差可能触发保守拒绝。
- 只允许一个在途查询，序号从 1 连续递增，最多 64 次。事件条数为 1 至 50。`status` 和 `events` 的本地权限、繁忙和范围错误不会发帧或消耗序号。`poll` 的任何错误都结束连接。`accept` 的 `Stale` 表示丢弃旧结果，其他错误结束连接。重连必须重新签名并等待新的批准。
- 仅向界面交付 `Update` 和有限错误分类。`Game::Unreachable` 表示无法探测，`None` 是缺失指标，`Some(0)` 是实际零值。`game_probe_latency_ms` 只表示游戏协议探测耗时，当前没有 SSH 耗时。事件只有枚举类型和级别，允许空列表，没有时间戳、玩家名或原始文本。
- 空闲撤权没有服务端推送。收到失效结果、断线或到期即结束，服务端会在查询和交付前复核。已经交给传输层的结果无法追回。服务端用 `session_expired` 同时表示会话过期和部分主动撤销，客户端统一报告 `Expired`。明确的设备吊销、主体禁用和权限修订失效报告 `Revoked`。
- 下一阶段由原生宿主实现严格的 SSH 主机认证、账户映射、配对元数据的可信配置与轮换、密钥库适配器及任务唤醒。界面接线前仍需验收正式传输适配器、远端断线、密钥生命周期、桌面封装和视图切换。禁止用模拟适配器作为生产信任来源。

## 离线复现

在工作区根目录使用已安装的 Windows Rust 工具链和 Linux musl 目标。`rust-lld` 适用于本次交叉编译环境。

```powershell
$env:CARGO_TARGET_DIR = "target/service-agent"
$env:CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER = "rust-lld"
$env:CARGO_INCREMENTAL = "0"
cargo fmt -p servicelink-core -- --check
cargo clippy --offline --locked -p servicelink-core --all-targets -- -D warnings
cargo test --offline --locked -p servicelink-core -- --test-threads=1
cargo test --offline --locked -p mossctl -- --test-threads=1
cargo clippy --offline --locked -p servicelink-core --target x86_64-unknown-linux-musl --all-targets -- -D warnings
cargo clippy --offline --locked -p mossctl --target x86_64-unknown-linux-musl --all-targets -- -D warnings
cargo test --offline --locked -p servicelink-core --target x86_64-unknown-linux-musl --no-run
cargo build --offline --locked --target x86_64-unknown-linux-musl -p servicelink-core --release --example link_fixture
cargo build --offline --locked --target x86_64-unknown-linux-musl -p mossctl --release
```

在 Linux 工作区根目录运行上一步输出的 `servicelink_core-<哈希>` 测试文件，按实际构建结果替换文件名。其余两项隔离测试仅在一次性 Linux 环境中以 root 启动。需要 `unshare`、私有挂载、PID 和网络命名空间权限，以及 Bash、Perl、OpenSSL 3、setpriv、timeout、mount 和常用 coreutils。缺失条件时直接失败，禁止在宿主直接运行 Perl 或 example。

```bash
out="$PWD/target/service-agent/x86_64-unknown-linux-musl"
"$out/debug/deps/servicelink_core-<哈希>" --test-threads=1
bash tools/mossctl/deploy/test-link-core.sh --pipes "$out/release/mossctl" "$out/release/examples/link_fixture"
bash tools/mossctl/deploy/test-link-core.sh --cleanup-check "$out/release/mossctl" "$out/release/examples/link_fixture"
# 在独立网络命名空间使用真实 OpenSSH 与 Rust 设备客户端
bash tools/mossctl/deploy/test-transport.sh --link-ssh "$out/release/mossctl" "$out/release/examples/link_fixture"
# 可选的原有 P2T 字节流回归
bash tools/mossctl/deploy/test-transport.sh --pipes "$out/release/mossctl"
```

## 联调证据与清理

[入口脚本](../../tools/mossctl/deploy/test-link-core.sh) 创建私有挂载、PID、网络和 proc，覆盖 `/run`、`/etc`、`/var/lib`、`/var/log`、`/tmp`、`/home`、`/root`，屏蔽 systemctl 和 logger。合成策略、日志、授权库和临时密钥只写入私有 tmpfs。复用原有 `read-device.pl pair` 生成一次性配对，通过设备 UID 在同一私有目录转换测试用 PKCS#8。密钥包装无调试、序列化或导出接口。入口不启动 SSH，不监听网络，不改宿主账户。

[独立服主驱动](../../tools/mossctl/deploy/test-link-core.pl) 通过 Unix socketpair 模拟 SSH 字节流，使用合成主机公钥 blob 和预设传输 UID。实际运行 Rust 客户端 UID 51001、`mossctl device-ssh` UID 52001、root 的 `auth ssh-read serve/list/show/approve/reject/revoke` 和 UID 53003 的 `mossctl worker`。检查内核对端身份和配对验签沿用服务端代码。socket 激活由测试驱动模拟，游戏探测为不可达，事件来自合成日志。每次重连都核对新的申请和批准。

| 场景 | 预期 worker 派发 | 断言 |
| --- | ---: | --- |
| 拒绝 | 0 | 待审期间不可查询，拒绝后终止 |
| 仅监控 | 1 | 事件在客户端被拦截，状态成功 |
| 查询中撤销会话 | 1 | 扣住真实 worker 的已完成响应，服主撤销后不交付观测值 |
| 双项批准后吊销设备 | 2 | 状态及两条脱敏事件成功，吊销后再次请求无新增派发 |

正常路径逐轮等待客户端、强制命令和服主进程退出，检查 broker 端点消失。最终回收 worker 和监听进程，核对派发数、IPC 清理和审计不含证明或日志哨兵。`--cleanup-check` 只在已验证待审且子进程仍活跃时注入退出码 73。入口等待命名空间退出后才报告成功，PID 命名空间终止剩余子进程，挂载退出释放临时数据。工作区构建缓存保留在 `target/service-agent`。

## 总工程师联调

[OpenSSH 入口](../../tools/mossctl/deploy/test-transport.sh) 的 `--link-ssh` 模式复用 P2T 隔离环境。需要额外的 iproute2、OpenSSH 客户端和服务端。只启用隔离网络的 lo，单次连接使用独立的 sshd 进程，固定强制命令。SSH 客户端使用预置临时主机公钥，只允许指定的临时登录密钥。此模式下 socketpair 只连接 Rust 和本地 ssh 进程，四个场景都经过 OpenSSH 握手。测试 UID 和主机公钥由独立测试环境提供，尚无生产传输适配器。

[合成观测样例](examples/observations.json) 同时供 Rust 和前端使用。`isolated` 由双权限场景中完成 `accept` 后的状态与事件逐字段验证。`zero` 由仅监控的单测核实。只有最终状态和脱敏事件可序列化。样例的 `events: null` 表示没有读取权限，空列表表示成功读取且无事件。这里不包含目标身份、会话、签名、凭据或原始日志，不能用作配对或授权输入。
