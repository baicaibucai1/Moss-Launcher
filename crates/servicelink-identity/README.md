# ServiceLink 原生设备身份（MS-P2F）

通用 API 提供显式创建的 Windows 临时工作区。另有独立的 [Windows 单设备测试入口](../../apps/servicelink/README.md)，仅该入口允许在固定私有目录中持久配对及重开。下述临时夹具的限制仍适用于通用 API。链接库、构造配对或调用 `Identity::production()` 都不会创建身份或建立连接。生产入口固定返回 `Error::Unavailable`。非 Windows 连临时入口也不可用，不会回退到内存、明文或 SSH Agent。仅测试目标含内存传输、故障注入和独立进程重开夹具。

## 信任输入

| 身份 | 在这里如何使用 | 外部责任 |
| --- | --- | --- |
| ServiceLink 设备 | 为预期服务和主体新建 Ed25519 密钥。登记材料只含公钥、服务及主体，指纹按原始公钥计算 SHA-256 | 服主在服务端另行确认邀请、公钥持有证明、设备 ID 及修订。测试入口只对待登记身份签署固定格式的邀请证明，不自批、不创建授权 |
| SSH 登录账户 | 配置绑定专用 `moss-read-…` 登录名与 UID，复用传输层的语法和范围检查 | 测试入口由服主独立预置账户映射，另用 DPAPI 保存专用登录材料。正式账户生命周期仍待实现 |
| SSH 主机 | 独立预置完整的 51 字节 Ed25519 SSH 公钥 blob，核对其 SHA-256、算法、长度及公钥，拒绝弱密钥和设备公钥复用 | 受信传输负责严格核验这台主机和预置账户，禁止首次连接自动信任。设备证明不能代替主机校验 |

`Pairing::new` 的来源必须是**原生侧独立核验过的服主结果**。构造器仅检查一致性、格式和本地时效，不能证明调用者取得了授权。应用应从可信渠道获得服务 ID、主体 ID、设备 ID、公钥指纹、两项修订、登录名、UID、主机公钥、实例、映射摘要、只读范围、TTL 和有效区间（Unix 秒，左闭右开）。不能从对端当前挑战、本地密文自身或 WebView 反推预期值。`Config::new` 只用于复用已有验证，内部回环参数不会被用于连接。

## 最小原生调用

下面的函数可由同一个原生任务分阶段调用。首次登记后，`Workspace` 与 `Identity` 都应留在原生侧。只把登记材料转给独立配对流程。示例不启动任何传输。

```rust
use servicelink_identity::{Identity, Pairing, Registration, Result, Session, Workspace};
use servicelink_core::{Target, VerifiedTransport};
use servicelink_transport::Enrollment;

fn register(service: &str, principal: &str) -> Result<(Workspace, Identity, Registration)> {
    let workspace = Workspace::temporary()?;
    let mut device = workspace.open()?;
    let registration = device.create(service, principal)?;
    Ok((workspace, device, registration))
}

// 仅在独立服主配对完成后调用一次。保存后仍然锁定。
fn record(device: &mut Identity, registration: &Registration, account: &Enrollment,
          approved: &Target, from: u64, until: u64) -> Result<Pairing> {
    let pairing = Pairing::new(registration, account, approved, from, until)?;
    device.record_pairing(&pairing)?;
    Ok(pairing)
}

// 可信的原生适配器提供已验证的独立通道。没有可用通道就不调用。
fn attach<T: VerifiedTransport>(device: &mut Identity, expected: &Pairing,
                                stream: T) -> Result<Session<T>> {
    device.load(expected)?;
    device.client(expected, stream)
}

fn step<T: VerifiedTransport>(device: &mut Identity, session: &mut Session<T>,
                              expected: &Pairing) -> Result<()> {
    device.recheck(expected)?;
    if let Some(delivery) = session.poll(device)? {
        let update = session.accept(device, delivery)?;
        // 原生侧仅在 Approved 及允许 monitor.read 后显式发起 status。
        if let servicelink_core::Update::Approved { actions, .. } = update {
            if actions.covers(servicelink_core::Reads::Monitor) {
                session.status(device)?;
            }
        }
    }
    Ok(())
}
```

- `create` 只允许空槽位。`pending` 以服务和主体找回待登记公钥，不能取出密钥。可关闭 `Identity` 后在仍存活的 `Workspace` 上再次 `open`。跨进程重开仅供测试，生产路径和长期持久化策略尚未开放。
- `record_pairing` 只接受与本机待登记公钥相同的结果。`load` 重新解密并逐字段匹配外部预期，才使设备就绪。重复载入先取消之前的客户端。`replace_pairing` 需要完整匹配旧配置、设备与登记不变、两个修订均不回退且至少一个前进。同修订的新配置拒绝写入，需服主提供新修订或重新登记。
- `client` 仅将私有的 `DeviceSigner` 交给原协议核心。核心只生成一次 `VerifiedChallenge`。回调签名前后检查内存中的会话标识、有效期、固定用途、身份、实例、权限范围及主机摘要，且申请截止时间不能超过配对期限。回调不读盘、不解锁、不调用 DPAPI、不弹窗、不联网。无通用签名或密钥导出 API。
- `Session` 不交出底层客户端。`poll`、`accept`、`status`、`events` 都需要原来的可变 `Identity`，在协议操作前和成功返回前校验文件、密文、权限、当前用户与期限。应放在原生工作任务运行，文件检查可能阻塞。等待审批及空闲时继续轮询，结果必须通过 `accept` 当场领取。范围与序号仍由核心控制。`Session::close` 关闭通道，`Identity::lock` 取消旧客户端并丢弃内存密钥。切换或退出时两者都调用，丢弃队列并清空旧展示。
- `rotate` 保留服务与主体，生成新设备公钥并恢复待配对状态。`revoke` 提交不含密钥的本地撤销记录，当前槽位不能重建。两者都先使排队签名、已签证明、审批和未领取结果失效。它们均不能撤销服务端授权，需要服主独立吊销。核心把会话与设备撤销都映射为 `Protocol(Revoked)`，收到时锁定并终止本连接，不能据此自动销毁设备。重新使用前必须重新确认服务端状态、重新证明并独立审批。

## Windows 保管与故障处理

- 用系统随机源创建一次性目录和 Ed25519 种子。`CryptProtectData` / `CryptUnprotectData` 仅当前用户范围，使用 `CRYPTPROTECT_UI_FORBIDDEN`，用途与工作区随机标识作为附加熵。密钥和配对元数据由 DPAPI 一起保护。密文外层 SHA-256 仅用于识别损坏，认证由 DPAPI 提供。解密后检查大小、固定格式、规范元数据和公私钥一致性。私钥没有 serde 表示。敏感临时缓冲区和系统输出清零，密钥用开启 zeroize 的 ed25519-dalek 管理。
- 只允许本地固定盘系统临时目录。逐层以不跟随重解析点的句柄核对路径并阻止改名，检查临时父目录的属主与删除子项、改写 ACL 或属主权限。仅信任当前用户、系统及管理员具有这些权限。随机子目录、锁文件、临时记录和主记录创建时即设置当前用户独占的受保护 DACL。按句柄拒绝非预期属主、额外 ACE、继承、重解析点及额外硬链接。线程模拟及无法确认用户时拒绝操作。不要为通过验收修改宿主 ACL。
- `exclusive` 文件零共享，单槽位同一时间只允许一个持有者。载入期间保留拒绝写入和删除的文件句柄。写 `pending.dat` 后同步，再按源文件句柄在同目录重命名到 `device.dat`，同步并回读。旧文件不会在新文件准备好之前截断。发现中断残留时阻断正常载入，`retire_interrupted` 仅能写入撤销记录。不会自动恢复旧授权。
- 最后一个工作区或设备引用释放时只清理本次创建且通过检查的固定文件和空目录。异常退出、文件被占用或权限不再可信时可能留下密文，拒绝递归清理。同步与重命名没有验证物理断电耐久性，也不保证介质擦除。

| 脱敏错误 | 原生调用方处理 |
| --- | --- |
| `Unavailable`、`UnsafeStorage`、`Protection` | 平台或安全前提不满足，停止使用，禁止降级 |
| `Busy`、`Missing`、`Exists` | 检查独占与生命周期，不能隐式覆盖或重建 |
| `Invalid`、`Mismatch`、`Unpaired`、`Locked`、`Revoked` | 停用旧会话，核对期望身份与服主决定 |
| `NotYetValid`、`Expired`、`Clock` | 拒绝使用，检查时钟和有效期 |
| `Corrupt`、`Storage`、`Interrupted`、`CommitUncertain` | 停止使用。提交结果不确定时重新打开核对，不能假定已撤销或直接重试。仅明确中断可执行上述撤销恢复 |
| `Protocol(…)` | 仅透出核心的封闭错误枚举。没有原始帧、路径、SID、凭据或系统诊断文字 |

**安全边界**　DPAPI 提供当前账户的静态加密。解锁时进程内存在明文密钥，没有 TPM 或硬件不可导出保证。无法抵御同用户恶意代码、进程内存读取、管理员、完整离线快照回滚或系统时钟被操控。墙钟与单调时钟只能缩短本地可用时间。服务端必须在挑战、审批、请求与结果交付时复核设备状态、修订、授权和映射。已经交付给其他进程的字节不能收回。真实登录凭据、独立配对结果来源、远端 UID 证明、与传输层 `Driver` 的取消联动、正式安全目录与桌面 IPC 仍待总工程师独立验收。不得把 `VerifiedTransport`、设备句柄或凭据传给 WebView。

## 离线复验

在工作区根目录执行。Windows 测试使用真实 DPAPI 与一次性合成身份，创建的子进程只有固定的无窗口测试程序。模拟审批只通过测试内存流进行。Linux musl 必须实际执行交叉编译产物以确认不可用路径。

```powershell
$env:CARGO_TARGET_DIR = Join-Path $PWD 'target/service-agent'
$env:CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER = 'rust-lld'
cargo fmt -p servicelink-identity -- --check
cargo clippy --offline --locked -p servicelink-identity --all-targets -- -D warnings
cargo test --offline --locked -p servicelink-identity --lib -- --test-threads=1
cargo test --offline --locked -p servicelink-identity --doc -- --test-threads=1
cargo test --offline --locked -p servicelink-core -p servicelink-transport -- --test-threads=1
cargo test --offline --locked -p servicelink-identity -p servicelink-core -p servicelink-transport --target x86_64-unknown-linux-musl --lib --no-run
```

在本机 Linux 环境按最后一条命令输出的路径逐一运行三个测试二进制，参数为 `--test-threads=1`。传输库的 `isolated_driver` 需要独立命名空间与专用脚本，普通回归默认忽略。
