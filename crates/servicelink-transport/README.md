# ServiceLink 原生只读传输

`servicelink-transport` 在单个原生任务内驱动 [servicelink-core](../servicelink-core/README.md)。`Driver::default()` 不启动线程或连接。每次显式启动只服务一个配对设备和一个实例，仅支持 [P2T 只读入口](../../tools/mossctl/README.md#ssh-read)。没有审批、续接、执行、文件传输、远程命令或 WebView 接口。

## 调用约定

在受信原生层取得独立核对过的 `Enrollment` 和 `Target`。前者包含专用登录名、预置 UID 及完整的 51 字节 Ed25519 SSH 主机公钥 blob。后者包含预期主机摘要、UID、服务、主体、设备、修订、设备公钥指纹、实例映射、申请动作和有效期。`Config::new` 核对两份材料和选中的账号，限制为 `127.0.0.1`、非零端口和 `moss-read-` 前缀的专用账号。应用不得从设备帧、网页或首次连接补全信任信息。

下面的调用在原生任务中执行。应用切换选择时先 `close` 并清空旧视图，再构造新配置。`start` 成功只表示任务已安排。保留返回的 `Cancel` 供另一个线程唤醒取消。`next` 的等待超时返回 `Ok(None)`，与会话本身的超时错误分别处理。

```rust
use servicelink_transport::{Cancel, Config, DeviceSigner, Driver, Enrollment,
    Error, Query, Reads, Target, Update};
use std::{net::Ipv4Addr, time::Duration};

fn select<S: DeviceSigner + Send + 'static>(
    driver: &mut Driver, port: u16, account: &str, trusted: Enrollment,
    target: Target, signer: S,
) -> Result<Cancel, Error> {
    driver.close();
    let config = Config::new(Ipv4Addr::LOCALHOST, port, account, trusted, target)?;
    driver.start(config, signer)
}

fn consume(driver: &mut Driver, apply: impl FnOnce(Update)) -> Result<(), Error> {
    let Some(n) = driver.next(Duration::ZERO)? else { return Ok(()) };
    let update = match driver.accept(n) {
        Err(Error::Stale) => return Ok(()),
        result => result?,
    };
    let sample = match &update {
        Update::Approved { actions: Reads::Monitor | Reads::Both, .. } => Some(Query::Status),
        Update::Approved { actions: Reads::Logs, .. } => Some(Query::Events(10)),
        _ => None,
    };
    apply(update);
    if let Some(q) = sample { driver.request(q)?; }
    Ok(())
}
```

- 每次使用前在当前选择上调用 `accept`，同步应用返回值。排队期间仅传递不透明的 `Notice`，不要再排队已经拆出的 `Update`。连接代次按对象身份匹配，核心任务持有 `Client` 并在兑换时调用 `Client::accept`。本地交接上限为 2 秒。较新的决定可覆盖尚未消费的待审提示，旧通知返回 `Stale`。
- `Pending` 表示设备证明已通过，审批仍由独立服主完成。兑换 `Approved` 后只允许批准的子集。状态和 1 至 50 条事件共用一个在途名额，取用结果前不能再次采样。每条连接最多 64 次查询。事件仅含类型和等级。不得记录原始消息、凭据或 SSH 输出。
- `Binding` 表示配置不符，`Unavailable` 表示本机未具备安全前提。`Authentication` 表示无法建立通过严格校验的会话通道，无法据此区分换钥、登录失败、对端退出等具体原因。`Protocol` 保留核心的有限分类。服主在查询中撤销可能得到 `Expired`，设备吊销得到 `Revoked`。P2T 无空闲撤权推送，下一次查询会复核。终止时清空视图、关闭任务。再次连接须重新证明并审批。

## 主机校验与平台限制

Linux 仅启用隔离验收配置。受信脚本先建立私有 mount、PID、net 和 proc，检查 PID 1 及命名空间变化，再挂载临时文件系统、创建合成账户和临时材料。仅启用隔离网络的 lo。`/run/moss-link` 是 root 控制的目录，绑定客户端 UID 和三个命名空间标识。`account` 来自隔离账户表，`known_hosts` 必须逐字节等于固定别名与唯一预置主机公钥的一行。适配器检查目录、文件类型、属主、权限、硬链接以及专用登录密钥的位置和模式，拒绝额外公钥和证书旁文件。

- 仅通过 `Command` 启动经检查的 `/usr/bin/ssh`。固定 `-4 -T -F none`、严格主机校验、单一主机密钥算法和专用公钥登录，清空继承环境。禁用个人配置、全局已知主机、主机学习、口令、交互、代理、转发、复用和本地命令。参数在数字地址处结束。服务端强制 `mossctl device-ssh`。stderr 丢弃，stdout 只供 P2T 解析。
- OpenSSH 命令行没有可移交的认证句柄。任务只向受控 ssh 的 stdin 预写一条有限字段的 `hello`。只有严格校验主机并成功登录的 SSH 会话才能传回远端通道数据。收到同一进程 stdout 的首字节后才创建核心，保留首字节供核心解析。核心生成的 `hello` 必须与已发帧逐字节一致，只确认一次。身份来源始终是独立预置、单密钥校验和专用登录绑定，首字节只表明通道有输出。启动、写入成功、诊断信息和挑战内自报的指纹均不能单独建立信任。核心校验设备公钥与完整的 19 行挑战后才可调用一次签名器。
- 适配器在初次排队 `hello` 前采集一次本地墙钟和单调时钟。核心核对预发帧后消费此时间标记，挑战起始时间不得早于预发时刻，15 秒期限也从预发时刻计算。跨秒到达的有效挑战可以正常处理。时钟回拨、过期或早于请求的挑战均拒绝，不自动重试。
- 系统 OpenSSH 无法独立证明远端内核 UID。本次隔离验收由同一可信部署方从合成账户表预置登录名与 UID，服务端另行核验内核身份。生产环境尚缺受信账户映射、变更与撤销机制。Windows 通用 `Driver::start` 保持关闭。独立的 [测试服通道](../../apps/servicelink/README.md)允许受信 Rust 模块使用已登记的主机、专用账户和受限文件。它使用固定系统路径、`CREATE_NO_WINDOW` 和非交互参数，显式提供系统 OpenSSH 所需的 `ProgramData`。不接收 WebView 传入的地址、凭据或命令。

## 驱动与回收

两条管道线程独占阻塞系统调用。输入队列最多 8 块，每块 4096 字节，另有当前读取块。写队列限制为一条 2048 字节帧，整帧写完才确认。输入溢出终止并报告 `Backpressure`。核心和原生任务只做非阻塞收发，有输入、写入确认、查询、取消或 EOF 时唤醒，空闲时最长休眠 10 毫秒后检查期限。连接引导限 12 秒，写入及半帧限 2 秒，应答上限 16384 字节。挑战、审批、查询和会话期限继续由核心按墙钟与单调时钟检查。

`Cancel::cancel` 只影响原代次。`close`、切换选择和析构都会取消并等待旧任务结束。终止时清空队列，释放管道，给本任务持有的子进程 250 毫秒退出时间，必要时仅终止该子进程并 `wait`，回收两条管道线程。签名器必须已解锁、非阻塞、一次性消费，不能在回调中等待网络或弹出交互。

## 离线复现

从工作区根目录运行。使用已安装的 Rust 工具链与 Linux musl 目标。

```powershell
$env:CARGO_TARGET_DIR = "target/service-agent"
$env:CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER = "rust-lld"
$env:CARGO_INCREMENTAL = "0"
cargo fmt -p servicelink-transport -- --check
cargo fmt -p servicelink-core -- --check
cargo clippy --offline --locked -p servicelink-transport --all-targets -- -D warnings
cargo test --offline --locked -p servicelink-transport -- --test-threads=1
cargo clippy --offline --locked --target x86_64-unknown-linux-musl -p servicelink-transport --all-targets -- -D warnings
cargo test --offline --locked --target x86_64-unknown-linux-musl -p servicelink-transport --no-run
cargo clippy --offline --locked -p servicelink-core --all-targets -- -D warnings
cargo test --offline --locked -p servicelink-core -- --test-threads=1
cargo clippy --offline --locked --target x86_64-unknown-linux-musl -p servicelink-core --all-targets -- -D warnings
cargo test --offline --locked --target x86_64-unknown-linux-musl -p servicelink-core --no-run
cargo build --offline --locked --release --target x86_64-unknown-linux-musl -p mossctl
cargo build --offline --locked --release --target x86_64-unknown-linux-musl -p servicelink-core --example link_fixture
cargo build --offline --locked --release --target x86_64-unknown-linux-musl -p servicelink-transport --example native_fixture
```

在一次性 Linux 环境内从工作区根目录运行。按 `--no-run` 的实际输出设置两个测试文件名。普通单测无需 root。隔离脚本需要 root、可用的命名空间和私有挂载权限，以及 Bash、Perl、OpenSSL 3、util-linux、timeout 和常用系统工具。真实回环另需 iproute2、OpenSSH 客户端、sshd 和 ssh-keygen。脚本缺权限或工具时直接非零退出，OpenSSH 文件缺失返回 3。不要单独执行内部 Perl、example 或受隔离保护的测试。

```bash
out="$PWD/target/service-agent/x86_64-unknown-linux-musl"
run=tools/mossctl/deploy
ctl="$out/release/mossctl"
core="$out/debug/deps/servicelink_core-<哈希>"
driver="$out/debug/deps/servicelink_transport-<哈希>"
"$core" --test-threads=1
"$driver" --test-threads=1
bash "$run/test-link-core.sh" --driver-pipes "$ctl" "$driver"
bash "$run/test-link-core.sh" --driver-cleanup "$ctl" "$driver"
bash "$run/test-link-core.sh" --pipes "$ctl" "$out/release/examples/link_fixture"
bash "$run/test-link-core.sh" --cleanup-check "$ctl" "$out/release/examples/link_fixture"
bash "$run/test-transport.sh" --pipes "$ctl"
bash "$run/test-transport.sh" --link-native "$ctl" "$out/release/examples/native_fixture"
bash "$run/test-transport.sh" --link-ssh "$ctl" "$out/release/examples/link_fixture"
```

- `--driver-pipes` 显式运行 Linux 普通单测中忽略的 `tests::isolated_driver`。仅测试构建提供 socketpair 入口。它验证临时主机与账户配置，使用相同的管道线程、驱动、真实合成设备签名、独立服主 CLI 和低权限 worker。SSH 握手为未覆盖项。`--pipes` 与 `--cleanup-check` 保留原有核心回归。
- `--link-native` 由 Rust 启动系统 OpenSSH。Perl 只负责临时 sshd、独立服主、模拟 socket 激活和断言。首先在同一个可用 broker 上仅更换 sshd 主机密钥，要求零签名、零派发、一次性设备端点仍在。随后以正确主机依次测试待审取消、拒绝、仅监控、查询中撤权、双权限读取后吊销设备，预期派发次数分别为 0、0、1、1、2。`--link-ssh` 继续运行原先的四场景回归。
- 每轮检查子进程退出、broker 套接字移除与派发数，最终检查监听端点和审计哨兵。`--driver-cleanup` 在待审时注入退出码 73，外层等待命名空间退出。密钥、授权库、账户、SSH 配置和合成日志只在私有 tmpfs 中存在。测试结束保留工作区构建缓存。

## 接入前置条件

1. 系统密钥库须提供不可导出的设备密钥句柄、显式解锁、用户隔离、轮换、撤销和删除。SSH 登录凭据与设备证明密钥分离。测试用临时 PKCS#8 仅供隔离夹具。
2. 完成真实设备注册和独立服主核对，安全下发与更新服务、主机公钥、专用账号和 UID、配对修订、实例映射与权限。主机换钥、映射改变和设备丢失均需重新核验。
3. 生产连接需要受信安装位置与文件权限验收、主机和登录凭据配置、专用强制命令及账户绑定、真实回环正反例和跨平台断线回收验证。无法证明绑定时保持关闭。
4. Tauri 接入前需单独审查原生任务生命周期、选择变更、界面清空与最小权限。只可向视图传递已兑换的脱敏数据和错误类别。不得向页面提供路径、凭据、原始帧、签名能力或任意命令。
