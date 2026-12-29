# Moss Service 服务端管理入口

`mossctl` 是 [Moss Service 设计](../../docs/moss-service-design.md) 的 Linux 实现。它在现有 Minecraft 和 `mossbridge-server` 旁边工作。支持登记实例、查看状态和脱敏事件、授予或撤销 Agent 的只读权限、[本机管理身份与离线配对](#local-auth)、[本机单连接只读原型](#local-read)、[受限 SSH 只读试验](#ssh-read)和[本机单实例更新演练](#local-drill)。游戏进程、玩家协议、世界、发布目录和防火墙继续由原有系统管理。

## 运行路径

```text
服主本机 CLI (UID 0) ───────────┐
SSH 专用账户 → mossctl agent ──┴→ /run/moss-control.sock
                                   │  每个请求由 systemd 启动独立 worker
                                   ├─ 读取内核对端 UID、当前策略与到期时间
                                   ├─ 按命令及实例检查权限
                                   ├─ systemd 只读状态、回环探测、日志事件
                                   └─ 结构化应答与 journal 审计
```

常驻的是 `moss-control.socket`，没有额外管理 TCP 端口。每个请求由 `moss-control@.service` 以 `moss-svc` 运行，最多同时 8 个连接，每个来源 3 个。worker 限制为 96 MiB、8 个任务、14 秒。套接字仅允许 root 和 `moss-control` 组访问。组成员还需通过策略鉴权。服务身份不能管理系统单元或改写策略。

## 首次部署

适用于 Linux、systemd、可用的 `systemctl`、`runuser`、`logger` 和本机用户管理工具。以下命令从仓库根目录在目标 Linux 架构执行。跨平台构建时也可以仅传送审核过的静态程序、`deploy` 中的模板和独立配置。实例路径、端口、系统用户名都使用示例值。

```sh
cargo build --locked --release -p mossctl
cp tools/mossctl/deploy/example.json ./moss-local.json
# 将样例改为目标机器上已有的游戏目录、单元和回环端口
target/release/mossctl check < ./moss-local.json
sudo sh tools/mossctl/deploy/install.sh "$PWD/target/release/mossctl" "$PWD/moss-local.json"
sudo systemctl is-active moss-control.socket
sudo mossctl instance list --json
sudo mossctl status survival --json
sudo mossctl logs survival --last 5 --json
```

- `schema` 为 1，`instances` 支持 1–32 个实例。每个实例使用独立的 ID、绝对游戏根目录、游戏及更新单元名、1024 以上的回环端口。配置文件最多 64 KiB。不要放入密码、密钥或外部地址。
- `check` 做静态校验。安装器拒绝覆盖已有目标，创建系统账户及组，将二进制放在 `/usr/local/bin/mossctl`，用 `init` 首次写入 `/etc/moss-control/config.json`。父目录为 `root:moss-svc 2750`，文件为 `0640`。安装中断时先核对已创建的项目，再修复剩余步骤。
- 变更前在主机上另存一份仅 root 可读的策略。服主用 `sudo mossctl configure < ./moss-local.json` 整体替换策略。它会覆盖授权列表，重新分配所有授权修订号并使旧 Agent 会话失效。日常单项授权请使用 `agents`。所有策略写入共用目录锁并原子提交。
- `status` 分别返回游戏协议探测、更新服务 `/healthz` 和两个单元的状态、内存及重启次数。探测失败与进程状态分开。实际运行的整合包版本和玩家准入状态没有可靠来源时显示 `unknown`。
- `logs` 仅检查游戏目录内 `logs/latest.log` 尾部最多 64 KiB，默认 20 行，允许 1–100 行。程序逐层拒绝符号链接，只接受单链接普通文件。返回事件类别和等级，无法识别的归类为 `other`，不转发原文、玩家名或聊天。`log_unavailable` 时检查 `moss-svc` 的目录遍历权限和文件读取权限。

## 服主与受限 SSH Agent

服主用 `sudo mossctl console` 进入本机交互环境。独立 Agent 使用专属非管理员 Unix 账户，主组为 `moss-control`，不加入其他组。每个身份单独登记。禁用密码，保持主目录、启动脚本及公钥配置不可由 Agent 修改。先落实 SSH 限制再启用密钥及授权。仅添加组成员或只配置 `ForceCommand` 无法提供完整隔离。

[SSH 模板](deploy/agent-sshd.conf.example) 仅供人工审阅，安装器不会启用它。示例限定公钥、强制命令、禁用转发、隧道、PTY 和用户启动脚本。公钥由 root 维护在 `/etc/moss-agent-keys/账户名`，为密钥限定 `restrict` 和可接受的来源。确保账户没有其他可用的登录方式、额外授权来源、sudo、旧面板、脚本或 RCON 访问。保留独立救援会话，用 `sshd -t` 和 `sshd -T -C` 核实目标用户的最终配置。该账户需能执行 OpenSSH 的强制命令。

```sh
# 在服主的受信会话内，给现有专用账户授权 15 分钟
sudo mossctl agents grant moss-reader survival 900
sudo mossctl agents list
sudo mossctl agents revoke moss-reader
# 单独授予脱敏日志权限
sudo mossctl agents grant moss-reader survival 900 --logs
```

`grant` 通过系统查询 UID，时限 1–86400 秒。未到期和已到期的同名或同 UID 记录都要先显式撤销。删除或复用系统账户前先撤销策略并停用原密钥。策略撤销阻止后续请求，SSH 层的公钥仍由服主管理。`agents list` 包含已过期记录，`expires_at` 为 Unix 秒。

从已核验主机身份的客户端执行，示例使用自有 SSH 别名。

```sh
ssh -T moss-test console
ssh -T moss-test 'status survival'
printf 'permissions\nuse survival\nstatus\nlogs --last 3\nexit\n' | ssh -T moss-test jsonl
```

- 交互式登录展示自己的权限和可用指令。`help`、`describe`、`capabilities`、`permissions`、`instance list` 和 `use` 用于发现及选择。单次 SSH 指令直接返回 JSON。`jsonl` 每行输入一条命令，输出一条 JSON，应逐条检查 `ok` 和 `error.code`。
- 没有 SSH 强制命令时，不要给 Agent 普通管理员 SSH 访问权。`SSH_ORIGINAL_COMMAND` 只作为受限解析器的输入。即使是服主，游戏侧也只支持观察。`init`、`configure`、`agents` 均为本机管理命令，受限入口无法调用。
- 系统为每次授权分配修订号。持续会话固定首次授权，逐次请求检查 UID、实例和期限，较慢的读取在返回前再次核对。撤权或过期后下一条请求拒绝。撤权后立即重授，旧会话收到 `session_expired` 并退出。空闲连接没有后台推送。
- `sudo journalctl -t moss-control -o cat` 可查请求和策略变更。请求记录 UID、解析成功的动作、授权后确定的实例与结果。日志查询和状态探测有开始记录。原始指令、用户日志及公钥不进入应用审计。日志留存依赖本机 journal 策略，尚无独立审计存储。

## 复测与退出

```sh
cargo test --locked -p mossctl -- --test-threads=1
# 限已登记两套实例、允许临时创建系统账户的隔离测试机
sudo python3 tools/mossctl/deploy/test-ssh.py --test-host
```

脚本用一次性账户、临时主机和客户端密钥、回环连接及 `sshd -i` 测试真实 SSH 会话。它读取同目录 SSH 模板，不修改常驻 SSH 服务。覆盖未登记拒绝、伪造 UID 拒绝、实例隔离、受限命令、日志授权、到期、撤权及立即重授。结束时撤销临时绑定并删除测试账户和密钥。若主机在测试中断电，核对 `moss-qa-` 开头的测试账户与授权后再复测。

停用时先撤销 Agent，停用对应 SSH 登录，再执行 `sudo systemctl disable --now moss-control.socket`。在途 worker 会自行退出。旧游戏与更新服务不依赖此套接字。升级同一协议的程序时先保存上一份二进制，校验新文件摘要，在同一文件系统原子替换，复查两个探测及日志。失败时恢复前一程序和对应策略。

本阶段未接入 ServiceLink 客户端、远程管理监听、更新申请及审批、启停、备份恢复、入服策略切换、端口接管和 AI 调用。旧版管理脚本的写入口仍独立存在，必须与 Agent 账户隔离。

<a name="local-auth"></a>

## MS-P2A 本机管理身份与离线配对

仅 Linux 本机受信管理员可以操作。除帮助外，`auth` 在进程内核验真实 UID 和有效 UID 均为 0，直接管理独立私有状态。不要给 Agent sudo、setuid 或代执行权限。Unix worker、SSH 强制命令、console 和 jsonl 没有该路由。现有安装器不会自动初始化管理身份。全程不需要新增监听、改防火墙、改 sshd 或操作游戏。

### 身份和权限

| 对象 | 来源与边界 |
| --- | --- |
| `serviceId` | 本机显式初始化生成的随机标识。可独立比对，不具备证书或远端信任根的性质 |
| `instanceId`、`serverId` | 前者是已登记的 `instances[].id`。可选的 `instances[].serverId` 仅表示玩家 V2 来源，按协议验证非零小写 UUID。玩家账户、UUID 和渠道不能登录管理面 |
| `principalId` | `owner` 固定对应本机 root。人工主体由服主创建，ID 长 1–48 个字符，以小写字母开头，仅用小写字母、数字和连字符。首次登记不会签发人工登录凭据 |
| `deviceId` | 成功验签时预分配，批准后才登记到设备表。关联邀请、主体、公钥指纹和设备授权版本。公钥保存在对应申请。设备不能单独代表人工身份 |
| `sessionId` | 非秘密关联 ID，关联服务、人工主体、设备、服务端入口、双授权版本和时间窗口。仅测试写入 P2A 模拟会话。P2B 本机只读会话限已验证连接，不写入离线会话表 |
| `agentId` | P1 的 `agents[].id` 与独立 Unix UID 绑定。只读入口和现有委派取交集，最多读取授权实例状态及单独允许的脱敏日志。与同名人工主体互不继承 |

每个主体、邀请上限和设备授权均有范围、允许集、拒绝集和起止时间。新授权从服务器当前时间生效。主动禁用或重新授权会增加主体修订号，作废全部相关未完成邀请及旧会话。已批准设备仍有各自上限，重新授权后仍需独立新会话。人员离职或设备丢失时应同时吊销相应设备。吊销仅增加该设备修订号并失效其会话，同一已批准公钥不能重新登记。每次评估重新加载当前状态，核验服务、主体、设备、会话、版本、入口、时限、目标及两份权限集。任何显式拒绝优先，其余未授予操作一律拒绝。授权名称不会启用执行器。

### 本机 CLI

以下每一行均接在 `mossctl auth` 后。操作命令末尾可加 `--json` 输出单行 JSON，默认缩进显示。成功返回 `{"ok":true,"data":...}`，失败返回非零退出码及 `{"ok":false,"error":{"code":"..."}}`。帮助用 `mossctl auth --help`。

```text
init
status
principals list
principals create ID SCOPE ALLOW UNTIL [DENY]
principals reauthorize ID SCOPE ALLOW UNTIL [DENY]
principals disable ID
invite create PRINCIPAL TTL SCOPE ALLOW UNTIL [DENY]
invite list
invite revoke INVITE
redeem < signed-request.json
requests list
requests show INVITE
requests approve INVITE FINGERPRINT SCOPE ALLOW UNTIL [DENY]
requests reject INVITE
devices list
devices show DEVICE
devices revoke DEVICE
sessions list
sessions check SESSION PERMISSION TARGET
sessions revoke SESSION
```

- `SCOPE` 为逗号分隔的已登记实例 ID，或显式全服务范围 `@service`。字面量 `service` 仍指同名实例。`TARGET` 为一个已登记实例或 `@service`。全服务授权包括后续新增实例，切勿复用已退役的实例 ID。创建或重授权主体、发邀请、批准及会话评估时锁定并读取当前 P1 配置。撤销、禁用和查阅不依赖该配置。
- `TTL` 为 1–3600 秒，限制兑换和审批。`UNTIL` 为独立的授权截止 Unix 秒，到点立即失效。邀请到期不得晚于授权截止。授权可以收窄，拒绝项逐层继承。设备视图的 `grant` 为批准上限，`effectiveGrant` 为当前主体与设备交集，未生效、禁用、吊销或无权限时为 null。实际目标仍须通过登记检查。
- `ALLOW` 与可选 `DENY` 均用逗号分隔。可选 `monitor.read`、`logs.read`、`diagnose.run`、`update.submit`、`update.request`、`update.deploy`、`release.publish`、`approval.decide`。另有只能在全服务范围授予的 `device.manage`、`identity.manage`、`audit.read`、`network.manage`。`sessions check` 仅做离线判定，返回 `assessmentOnly`，不执行动作。生产版通常看到空会话列表。

全服务授权决定可选实例的范围。检查日志、诊断、更新、发布或审批权限时，必须明确指定一个已登记实例。仅 `monitor.read` 同时支持实例和全服务视图。设备、身份、审计和网络管理仅接受 `@service` 目标。

### 一次配对的输入与核对

1. 首次在可信 root 会话执行 `mossctl auth init --json`，记录 `serviceId` 并单独核对。现有机器先查 `mossctl auth status --json`。确认授权主体及实例后创建限期授权。以下为受信 Bash 的命令片段，使用已登记的示例实例。

```bash
until_ts=$(($(date +%s) + 1800))
mossctl auth principals create alice survival monitor.read,logs.read "$until_ts" --json
# 由服主预先配置受信的、只从 stdin 读取的本地接收程序，关闭命令跟踪和输入输出录制
mossctl auth invite create alice 300 survival monitor.read "$until_ts" --json 3> >("$trusted_receiver")
```

2. `trusted_receiver` 是管理员指定的独立安全接收程序的绝对路径，本项目未附生产接收器。没有安全接收器时只运行下方隔离测试。需要在 root 上下文建立管道，常规 sudo 会关闭 fd 3。创建成功提交后，只有 fd 3 收到一行含 `serviceId`、`inviteId` 和 `secret` 的 JSON。fd 3 必须是 root 私有匿名管道，不能与标准流共用。普通 stdout、错误、查询、审计均无法取回秘密。不要使用终端、命令参数、URL、环境变量、公共临时文件或日志传送秘密。管道写入成功仅表明内核接收，接收端仍需确认。丢失时撤销再创建。
3. 设备端独立核对服务 ID，在本地生成 Ed25519 密钥。离线申请正文严格只有五个字符串字段，包含收到的三个字段、`publicKey` 和 `signature`。秘密和原始公钥分别为 32 字节，签名为 64 字节，统一使用小写十六进制。用 Ed25519 对下列五行 UTF-8 原文签名，字段替换为实际值，行间单个 LF，末尾无换行。该格式仅用于离线文件，远程传输、证书、管理协议握手仍待审查。

```text
moss-pair-v1
<serviceId>
<inviteId>
<secret>
<publicKey>
```

4. 申请含一次性秘密。用 root 私有匿名管道或 root 私有单链接普通文件从 stdin 交给 `mossctl auth redeem --json`，最多 4096 字节。推荐管道，临时文件限受控内存目录并及时清理。CLI 拒绝终端、额外字段、跨服务申请、无效证明或重复兑换。邀请验证材料为随机 256 位秘密的 SHA-256，定长比较，验签调用 Ed25519 严格验证。五次秘密或证明验证失败会撤销该邀请。成功后清除验证材料并原子进入 `pending`，此时没有设备权限。
5. 用 `requests list` 查看待审项，再用 `requests show INVITE` 对照主体、设备 ID、授权上限及两种到期时间。请通过独立渠道核实设备公钥 SHA-256 指纹，使用原始 32 字节公钥计算，结果为 64 位小写十六进制。审批时显式传入核验过的指纹和实际授权。服务端重新检查服务、当前主体版本、时间、权限及实例。拒绝用 `requests reject`，撤回未使用或待审邀请用 `invite revoke`。批准后用 `devices revoke` 吊销。状态为 `created → pending → approved / rejected`，前两个状态也可转为 `expired / revoked`。终态不可重用。没有后台定时器，在下一次受锁操作中结算过期。

### 状态、审计和恢复

- 固定目录 `/var/lib/moss-control-auth` 归 root，模式 `0700`。`lock` 和 `state.json` 必须为 root 所有的单链接普通文件，模式 `0600`。拒绝不安全父目录、符号链接、过宽权限。管理员应确保该路径不在任何玩家服务导出范围内。worker 无需访问。目录存在即拒绝初始化，缺失或损坏不自动重建。
- 采用本机小规模 JSON 快照，复用 serde、标准库文件锁与 P1 的同目录原子替换方式，避免独立数据库进程。仅支持正确实现文件锁、原子重命名与 fsync 的本地文件系统。每次对独立 `lock` 取排他锁，重读校验 schema 1、摘要和跨表引用，写私有临时文件并同步，首次禁止覆盖，后续原子替换，再同步目录。校验摘要用于发现意外损坏，没有抵御恶意 root 或完整快照回放的能力。新增记录及重授权限制在 6 MiB 内，快照上限 8 MiB，给撤销和审计保留余量。当前无自动归档或跨版本迁移。时钟早于最后一次事务会拒绝，先核查系统时钟。
- 每次已加载状态的操作将脱敏审计一起提交，含查询、拒绝、过期、吊销和会话失效。保留最近 256 条，包含事件、Unix 秒、来源、操作者、已知目标、结果和原因码。通过 P1 的 `/usr/bin/logger -t moss-control` 投递 journal。无法进入事务的拒绝和交付故障也尝试投递。快照写入失败不返回成功或交付秘密。logger 返回失败时在应答附加 `journalWarning: audit_delivery_failed`，已提交操作不回滚。logger 成功不保证 journal 最终留存。用 `sudo journalctl -t moss-control -o cat` 核查。
- 常见拒绝包括 `access_denied`、`private_pipe_required`、`private_input_required`、`invalid_request`、`invalid_proof`、`service_mismatch`、`invite_expired`、`invalid_stage`、`fingerprint_mismatch`、`scope_exceeded`、`explicit_deny`、`stale_grant`、`device_revoked`、`session_expired`。交付写入失败会尝试撤销，返回 `delivery_failed_revoked` 或 `delivery_uncertain`。检查 `error.inviteId` 和邀请列表。发生 `commit_uncertain`、中断或输出丢失时先查当前状态，禁止盲目重放或恢复旧快照。孤立临时文件不参与授权。
- 升级前停止本机身份写入，在独立保密位置备份完整目录及 P1 配置，核对服务 ID 和最近吊销记录。出现 `state_invalid`、`unsafe_state`、`state_unavailable`、`state_too_large`、`schema_unsupported` 或部分初始化时保留现场，人工核查后离线恢复同版完整可信副本。必须先补齐备份后的吊销和禁用记录、复核未完成邀请，无法确认时保持停用。不要删库重建。回退 P1 时保留独立身份目录，若配置启用了可选 `serverId` 要恢复兼容字段并保留最新 Agent 撤销，旧二进制会拒绝未知字段。

### Linux 隔离验收

```sh
cargo fmt -p mossctl -- --check
cargo test --locked -p mossctl -- --test-threads=1
cargo clippy --locked -p mossctl --all-targets -- -D warnings
cargo check --locked -p mossctl --target x86_64-unknown-linux-musl --all-targets
cargo build --locked -p mossctl --target x86_64-unknown-linux-musl
sudo bash tools/mossctl/deploy/test-auth.sh "$PWD/target/x86_64-unknown-linux-musl/debug/mossctl"
```

若使用独立 `CARGO_TARGET_DIR`，替换最后一行的构建目录。仅在授权的隔离 Linux 环境运行脚本，需要 Bash、util-linux、OpenSSL 3、核心命令、可用的私有挂载命名空间和静态二进制。脚本在独立命名空间内覆盖测试视图的 `/etc` 和 `/var/lib` 为 tmpfs，将 logger 替换为失败测试程序。覆盖非 root 拒绝、跨进程稳定身份、真实 OpenSSL 离线签名、双进程并发兑换、审批上限、撤销、文件权限、只读文件系统失败和审计降级。真实 journal、systemd 和 SSH 联调需由总工程师在授权测试机另行复测。

<a name="local-read"></a>

## MS-P2B 本机单连接只读原型

默认关闭，无安装项。服主显式执行 `sudo mossctl auth live serve UID`。每个进程只接受该非 root Unix 用户的一条本机设备连接。受限 SSH Agent 和已登记的 Agent UID 不能使用此入口。设备端只持自己的 Ed25519 私钥，无需读取身份库或加入 P1 控制组。

- 服主启动的本机进程独占访问 P2A 身份库的权限，与其他受信 root CLI 共用原来的短事务锁。它从已批准配对取公钥，验证一次性证明。挑战、待审申请和只读会话仅保存在该进程内，断开或退出后销毁。等待批准和等待读取结果时都不占用身份锁。
- 另一条受信 root CLI 经独立的服主 Unix 套接字查看申请、核对摘要并限权批准或拒绝。设备协议没有审批准入点。进程只签发绑定当前连接的 `ReadOnly` 会话，不能靠会话 ID 恢复。
- 身份进程逐次授权。只有通过检查的单实例状态或脱敏日志查询可以送到原有 `/run/moss-control.sock`。低权限 worker 仅解析固定读取类型、核对目标映射并执行原来的观察函数。它没有身份库权限，也不签发会话。身份进程收到结果后再次读库核验并检查实例映射，再放行应答。P1 SSH 和 P2A 离线评估继续走各自入口。

### 服主核对与撤销

先完成上文 P2A 配对。示例使用已在主体和设备两层获得 `survival` 读取权限的设备，以及与 Agent、worker 分离的专用本机用户 1001。生产接入前需审查客户端及密钥保管，仓库只附隔离验收客户端。下列 root 命令在受信终端执行，末尾可加 `--json`。

```sh
# 终端一，前台运行，等待一条设备连接
sudo mossctl auth status --json
sudo mossctl auth live serve 1001 --json

# 终端二，设备完成证明后，查看并核对具体申请
sudo mossctl auth live list 1001 --json
sudo mossctl auth live show 1001 "$request" --json
# 从 show 取 digest。确认后仅批准状态查询，最长 60 秒
sudo mossctl auth live approve 1001 "$request" "$digest" monitor.read 60 --json
# 如选择拒绝，用下行代替 approve
# sudo mossctl auth live reject 1001 "$request" --json

# 对已批准的连接，按返回的 sessionId 撤销
sudo mossctl auth live revoke 1001 "$session" --json
# 如需长期吊销该设备，或禁用主体的全部设备，分别使用
# sudo mossctl auth devices revoke "$device" --json
# sudo mossctl auth principals disable alice --json
```

`request` 取待审项的 `proposal.requestId`。核对 `serviceId`、主体、设备、独立渠道取得的指纹、双修订号、实例、映射摘要、动作、`reviewUntil` 和 `expiresAt`。只有 `show` 记录了对该申请的查看并返回提案的 SHA-256 摘要。批准时必须同时匹配请求 ID 和摘要，服务端再核对当前授权。动作参数只能取 `monitor.read`、`logs.read` 或 `monitor.read,logs.read`，须为申请的子集。时长为正整数秒，不得超过申请时长。批准应答和 `live list` 可核对实际权限与截止时间。同机 root 是唯一审批身份，程序无法判断操作终端前的人是否认真核对了内容。

`auth status` 中 `localReadOnly` 表示此二进制支持的本机能力及默认关闭策略。查指定进程用 `auth live list UID`，连接前或证明前返回空数组，进程未启动或已退出返回 `ipc_unavailable`。`pending` 与 `sessions` 仍统计 P2A 快照中的待审配对与离线会话。`auth sessions list/check/revoke` 仅处理该表，不能查看、恢复或撤销在线连接。`remoteLogin` 和 `credentialIssuance` 保持 false。

### 设备流与证明编码

服务端在 root 所有的 `/run/moss-read-1001/` 下建立两个 Unix 流套接字。目录模式 `0711`，`owner` 为 root 所有、`0600`，`device` 为指定 UID 所有、`0600`。监听端额外核对内核 `SO_PEERCRED`。拒绝 UID 0、65534、4294967295 和策略中的 Agent UID。连接一经接受立即撤下设备监听。设备客户端应检查服务端对端 UID 为 0，妥善保管私钥和连接描述符，不能共享账户或转交连接。仅允许本机使用，禁止转发。

设备按顺序收发 UTF-8 JSON Lines，每帧以一个 LF 结束。以下仅展示各阶段发送的一行，需逐步等待应答。示例的最后一行需要服主批准两项读取权限，按上文仅批准状态时会收到 `scope_exceeded`。

```jsonl
{"op":"hello","serviceId":"svc-…","deviceId":"dev-…","instance":"survival","actions":"monitor.read,logs.read","ttl":180}
{"op":"proof","signature":"<128位小写十六进制>"}
{"op":"status","instance":"survival","seq":1}
{"op":"logs","instance":"survival","seq":2,"last":5}
```

1. `hello` 指明一个已登记实例，不接受隐式目标和 `@service`。服务端从已批准配对中解析主体和公钥，检查有效权限，返回 `data.stage=challenge`、`messageHex` 和 `proofUntil`。将十六进制解码为下列 18 行 ASCII 字节，字段按顺序替换，行间单 LF，末尾无 LF。整数使用无前导零十进制，时间为 Unix 秒，指纹、映射和随机数均为 64 位小写十六进制。映射为整个已登记实例的紧凑 serde_json 序列化结果的 SHA-256，包含根目录、单元、端口和已配置的玩家服务引用。连接与申请各有独立 128 位随机 ID，nonce 使用 32 字节系统随机数。

```text
moss-local-read-v1
<serviceId>
<principalId>
<deviceId>
<fingerprint>
<principalRevision>
<deviceRevision>
<connectionId>
<requestId>
<instance>
<mapping>
<actions>
<ttl>
<requestedAt>
<proofUntil>
<reviewUntil>
<expiresAt>
<nonce>
```

2. 客户端核对用途、服务、主体、设备、指纹、请求参数及期限后，用已配对 Ed25519 私钥签名解码出的原始字节。服务端严格验签，一次尝试即消费挑战。严禁复用邀请秘密。成功返回 `stage=pending`、`requestId` 和 `reviewUntil`，此时只等待服主决定。批准后同流另收 `stage=active`、`sessionId`、`requestId`、`instance`、`actions` 和 `expiresAt`，拒绝则收到 `rejected` 并关闭。
3. 每次查询显式附同一实例和从 1 连续递增的 `seq`。成功返回 `data.seq` 与 `data.observation`。状态只投递游戏可达性和数值、玩家 HTTP 健康与状态码、两个单元的固定状态和资源计数。日志只返回 `events-only` 的等级和类别，`last` 为 1–50。错误使用 `ok=false` 和 `error.code`。活动期的 `scope_exceeded` 与 `invalid_limit` 消耗序号，可继续下一请求。未知字段、乱序、重复、超限帧、过期、状态异常或 worker 应答不合约时关闭。不得流水发送。

### 时限、授权和恢复

- 每 UID 同时只启动一个进程，设备仅接一次，服主监听 backlog 为 1。等待连接最多 30 秒，首帧最多等 15 秒。自 `hello` 起证明窗口最多 15 秒、待审最多 60 秒、申请时长 1–300 秒。会话截止取申请、主体授权、设备授权、批准时刻加批准时长四者最早值。阶段另有单调时钟检查。每连接同时最多一个在途读取，最多 64 个查询序号和 192 次事件处理。输入帧至多 2048 字节、应答 16384 字节，含 LF。读到首字节后限 2 秒收完，worker 总等待最多 16 秒，写入一次非阻塞完成，否则断开。服主 CLI 等待回复最多 4 秒。
- 服主进程先取 P1 配置目录共享锁，再限时获取 P2A 身份锁，核验配对、入口、双修订号、授权时间、拒绝项、目标和批准范围。提交审计后再检查时限，在锁内仅尝试非阻塞派发或发送。worker 用本机受信进程送来的固定读取结构，禁止设备选路径、单元、命令或 UID。它在读取前后复核实例映射。返回时服主进程重新取锁和读库，再按本次查询校验字段和限额。设备撤销、主体禁用及重授生效后，旧连接的下一次请求或在途结果均被拒绝。撤销无法收回已写入内核发送队列的数据，也不强行停止在途 worker。
- 沿用 P2A schema 1 和权限，无迁移。仅审计保留在线关联信息。`moss.auth.live.*` 使用原有 256 条历史，`target` 字符串内为 JSON，含连接、UID、序号和已确定的主体、设备、申请、实例、动作及会话关联 ID。服主进程另外向 stderr 输出脱敏事件，worker 保留原有 journal 路径。快照中的成功代表授权决定，不能证明对端已收包。状态或写入异常时不派发、不放行结果，快照不可写时查进程错误和可用的外部审计。不要记录设备流、签名、挑战或原始日志。
- `review_required` 时重新核实当前 `show`。`stale_grant`、`stale_target`、`session_expired`、`worker_unavailable`、`configuration_busy` 等失败先核对授权、映射和 worker 版本，确认后重新连接、证明并审批。断开、拒绝、重启后禁止凭旧 ID 恢复。异常退出可能遗留 `/run/moss-read-UID`，遇到 `runtime_busy` 先确认旧进程已退出和目录归属，再人工处理该临时目录。正常退出自动移除端点。回退前结束所有 live 进程并按上文备份，恢复经审核的 P2A 程序，保留当前授权库与撤销记录，不恢复旧快照。安装器、常驻监听及 SSH 配置均无改动。

### 在隔离 Linux 上复现

```sh
export CARGO_TARGET_DIR="$PWD/target/service-agent"
cargo build --offline --locked -p mossctl --target x86_64-unknown-linux-musl --release
ctl="$CARGO_TARGET_DIR/x86_64-unknown-linux-musl/release/mossctl"
sudo bash tools/mossctl/deploy/test-auth.sh "$ctl"
sudo bash tools/mossctl/deploy/test-live.sh "$ctl"
```

仅在可丢弃的 Linux 测试环境运行已审查的静态程序和脚本。需要 root、Bash、util-linux 的 unshare / mount / setpriv、coreutils、sed、OpenSSL 3、Perl 和 IO::Socket::UNIX、IPC::Open2、Socket。将 [test-live.sh](deploy/test-live.sh) 和 [test-live.pl](deploy/test-live.pl) 放在同一目录，始终由 Bash 脚本启动。必须允许独立挂载、PID、网络命名空间和私有 proc。脚本在执行程序前用 tmpfs 覆盖测试视图的 `/run`、`/etc`、`/var/lib`、`/tmp`，屏蔽 logger 和 systemctl，隔离失败立即退出。测试中的审计投递告警符合预期。

验收使用两个临时密钥、两个非 root 设备进程、独立 root CLI、真实低权限 worker 和两个合成实例。脚本代替人手核对测试提案后调用服主命令。它模拟 socket activation 和 SSH 强制命令环境，不创建系统账户，不运行 sshd 或游戏。回环不可达、单元状态未知，事件来自合成日志。设备 UID 无法直读日志、配置或身份库，worker UID 可读日志，无法读取身份库或写配置。检查并发读取、越界零派发、空闲及在途撤销、设备隔离、立即重授、映射替换和临时损坏快照。此验收不证明真实 systemd 限制、SSH 登录、journal 留存或线上服务健康。

<a name="ssh-read"></a>

## MS-P2T · 经受限 SSH 的单连接只读试验

默认关闭。只提供独立的强制命令与临时 Unix 套接字。Moss 不监听 TCP，不安装 SSH 规则，不管理账户或防火墙。`auth status` 的 `sshReadOnly` 描述试验能力。`remoteLogin=false` 仍表示 Moss 没有自己的远程登录服务。只有服主启动的一次性进程能接受本次申请。安装、审查和联调由总工程师负责。

### 职责与信任边界

```text
模拟设备 UID 51001  ── 临时 SSH 登录密钥 + 严格主机校验 ──→  隔离 sshd
    │                                                       │
    │ 配对私钥仅用于本地签名                           UID 52001 固定命令
    │                                                mossctl device-ssh
    │                                                       │ JSONL
    └── SSH 同一通道收应答 ←────────── /run/moss-ssh-read-52001/device
                                                            │
服主本机 root CLI ── /run/moss-ssh-read-52001/owner ──→ root 服主进程
                                                        │   └─ P2A 配对、审批、审计、撤权
                                                        └─ /run/moss-control.sock
                                                            └─ 低权限 worker 观察指定实例
```

- **设备**独立保存 SSH 主机公钥与 `serviceId`、主体、设备 ID 和配对指纹的对应关系。登录密钥和 P2A Ed25519 设备密钥独立。SSH 提供主机鉴别和加密，设备仍需证明已配对私钥的持有权。签名前必须核对申请，禁止盲签 `messageHex`。不传私钥、邀请秘密或可恢复会话的凭据。
- **SSH 账户**使用独立 UID 和组，不属于 `moss-control`、`moss-svc`、游戏组或 sudo 组。禁止共享主目录、登录密钥、描述符和其他登录途径。采用 [独立模板](deploy/device-sshd.conf.example) 中的 `ForceCommand /usr/local/bin/mossctl device-ssh`，只接受公钥。以 root 维护登录密钥文件，建议限定 `restrict` 与来源。排查其他授权来源、环境变量注入、系统启动脚本及可写的 shell 初始化文件。登录 shell 必须能执行固定命令。使用 `sshd -t` 和 `sshd -T -C` 核对最终策略。模板不随安装器启用，不能与 P1 账户混用。
- **强制命令**只接受无参数、无 PTY、无 `SSH_ORIGINAL_COMMAND` 的连接。服务端真实和有效 UID 必须相同，本试验限定常规账户 1000–59999，排除低位系统账户、高位动态账户及保留值。只根据内核 UID 构造设备路径，检查根目录、套接字类型、属主、模式及 root 对端。代理只解析并重编码 `hello / proof / status / logs`，没有 owner、worker、路径选择、转发或命令执行接口。设备主动发来的 UID、入口、角色、会话 ID、额外字段和其他动作均无效。
- **服主进程**及审批 CLI 均要求真实和有效 UID 为 0。目录 root `0711`，`owner` 为 root `0600`，`device` 为指定 UID `0600`，接收后即移除设备监听。双方使用 `SO_PEERCRED`。启动及每次判定均排除策略中登记的 Agent UID。内核只能确认本机进程身份，不能证明某 UID 一定通过 sshd 进入。必须保护专用账户，同 UID 的其他本机进程也可能抢占这一次连接。SSH 主机指纹来自服主和设备独立预置，未使用 SSH 会话密钥导出或硬件远程证明。受信边界包括 root、sshd、强制命令、临时端点和设备密钥保管。
- **授权与 worker**复用 P2B 的锁、配对公钥、双修订号、拒绝优先、实例映射、逐请求和回包前复核。`sshReadOnly` 仅允许本次批准的单实例读取，不能从离线会话表反序列化。只有 root 在授权事务内能派发固定结构到 worker，SSH 观察附 `ssh=true` 作为审计来源，本机帧保持原格式。worker 不接触身份库或签名，回包还要通过固定字段和事件投影检查。使用同版 broker 和 worker。

### 服主操作和完整时序

先完成 P2A 配对，独立核对设备公钥指纹。以下均为受信本地终端的示例。`host_pin` 是已核验的 SSH 主机公钥**二进制 blob** 的 SHA-256，64 位非全零小写十六进制。对隔离试验生成的 Ed25519 公钥文件，可用 `cut -d ' ' -f2 host.pub | base64 -d | sha256sum` 取第一列。它与设备原始 32 字节公钥的指纹分开保管。不得用连接时自报的值建立信任。

```sh
# 服主终端一，在现有受信会话内显式开放一次 SSH 设备申请
sudo mossctl auth ssh-read serve 52001 "$host_pin" --json

# 服主终端二，核对这次申请
sudo mossctl auth ssh-read list 52001 --json
sudo mossctl auth ssh-read show 52001 "$request" --json
sudo mossctl auth ssh-read approve 52001 "$request" "$digest" monitor.read 60 --json
# 如选择拒绝，以此替代 approve
# sudo mossctl auth ssh-read reject 52001 "$request" --json
# 撤销已批准的这一条连接
sudo mossctl auth ssh-read revoke 52001 "$session" --json
```

1. `serve` 启动后等待一条连接。设备用临时独立 `known_hosts` 严格校验主机并打开无 PTY、无远程指令的 SSH 会话。主机未知、密钥变化或和预置服务绑定不一致时立即中止。测试客户端固定使用 `127.0.0.1`、`-F none`、`StrictHostKeyChecking=yes`、`GlobalKnownHostsFile=none`、`IdentitiesOnly=yes`、`IdentityAgent=none`，不从用户配置、默认身份或 agent 取密钥。
2. 经固定命令送入与 [P2B](#local-read) 同格式的 `hello`。服主进程从配对表确定主体、指纹和授权，检查实例及申请，返回 `stage=challenge`、`messageHex` 和 `proofUntil`。解码后共 **19 行 ASCII**，逐行单 LF，末尾无 LF。第 1 行为 `moss-ssh-read-v1`，第 2–18 行完全沿用 P2B 顺序，第 19 行为 `hostKeySha256`。本机 `auth live` 仍只使用原有 18 行 `moss-local-read-v1` 及 `/run/moss-read-UID`，禁止转发本机套接字。
3. 设备严格检查字段数量、编码、用途、主机、服务、主体、设备、指纹、修订、实例、动作、TTL 和时间，核对 `conn-`、`req-` 各带 32 位小写十六进制，映射及 nonce 各 64 位。Unix 秒用规范十进制。要求 `requestedAt ≤ 当前时间 < proofUntil`、`expiresAt ≤ requestedAt + ttl`，证明和审批截止分别取申请开始加 15 秒、60 秒与 `expiresAt` 的较早值。拒绝额外动作、错误来源和时钟异常。用配对密钥签名完整原始字节，发送 `proof`，当次挑战一次消费。验签后仅收到 `pending`，必须停发并等候第二条应答。
4. 服主从 `list` 取 `proposal.requestId`。`show` 时检查 `entry=sshReadOnly`、`hostKeySha256`、服务、主体、设备、设备指纹、双修订号、实例、映射摘要、申请动作与期限。`digest` 是包含入口和主机指纹的完整提案按紧凑 serde_json 编码后计算的 SHA-256。仅同一进程查看过的申请可批准。使用 `approve UID REQUEST DIGEST ACTIONS TTL`，`ACTIONS` 取 `monitor.read`、`logs.read` 或 `monitor.read,logs.read` 且只能缩权。批准时长不得超过申请上限和剩余授权窗口。`reject` 关闭连接。设备端没有审批操作。
5. `active` 包含 `entry`、`hostKeySha256`、`requestId`、`sessionId`、`instance`、`actions`、`expiresAt`。设备核对实际许可后，按同一实例、连续 `seq` 发起状态或脱敏事件读取，逐条等待结果。`sessionId` 只用于关联和本机撤销，不能用于恢复。中断重连必须重开一次入口，重新证明、查看及批准。

下列片段按不同阶段摘录，ID 和摘要使用占位符，时间仅作示意。每行独立发送或接收。示例中服主把双项申请缩至状态读取，随后日志请求被拒。

```jsonl
{"op":"hello","serviceId":"svc-…","deviceId":"dev-…","instance":"survival","actions":"monitor.read,logs.read","ttl":180}
{"ok":true,"data":{"stage":"challenge","messageHex":"…","proofUntil":1900000015}}
{"op":"proof","signature":"…"}
{"ok":true,"data":{"stage":"pending","requestId":"req-…","reviewUntil":1900000060}}
{"ok":true,"data":{"stage":"active","entry":"sshReadOnly","hostKeySha256":"…","requestId":"req-…","sessionId":"ses-…","instance":"survival","actions":"monitor.read","expiresAt":1900000070}}
{"op":"status","instance":"survival","seq":1}
{"ok":true,"data":{"seq":1,"observation":{"instance":"survival","mode":"observe","game":{"reachable":false,"online":null,"max":null,"protocol":null,"latencyMs":null},"playerHttp":{"healthy":false,"status":null},"gameUnit":{"active":"unknown","restarts":null,"memoryBytes":null},"updateUnit":{"active":"unknown","restarts":null,"memoryBytes":null}}}}
{"op":"logs","instance":"survival","seq":2,"last":2}
{"ok":false,"error":{"code":"scope_exceeded"}}
```

### 限额、失败及恢复

- 每个入口每 UID 一个前台进程，只接一次，不排队恢复。不同 UID 可以并发，服主和 worker 等待期间释放授权锁。连接等待 30 秒，首帧 15 秒，申请 1–300 秒，证明和待审窗口都从申请时刻起算。会话截止取主体、设备、申请和批准时长中的最早值。代理额外设 315 秒单调时钟上限，授权截止由服主进程执行。每连接 64 个连续查询序号、最多 192 次 broker 事件，一次一个在途请求。`last` 为 1–50。
- UTF-8 JSONL，含 LF 的输入最多 2048 字节，应答最多 16384 字节。首字节后限 2 秒，worker 等待最多 16 秒，服主 CLI 等待 4 秒。写入仅尝试一次非阻塞发送，短写、背压、半关闭、EOF、提前输入、乱序和重复帧均结束本次通道。忽略任何被截断的尾帧。活动期 `scope_exceeded` 和 `invalid_limit` 消耗序号，可以继续。`rejected`、`invalid_proof`、`session_expired`、`device_revoked`、`stale_grant`、`deadline_expired` 等终止连接。`review_required` 要求服主重新核对本次 `show`。
- 仅保留 P2A schema 1 的审计和身份，在线会话不落盘。审计目标含入口和关联 ID，SSH 设备来源 `ssh.device`，审批来源 `local.uid`，worker 标记 `ssh.readOnly`。代理不输出原始输入或调试正文。代理在送达 broker 前拒绝的错误可能只留下断开事件。不得录制设备流、挑战、签名、密钥、玩家数据或原始日志。SSH 服务自身的日志策略需另外核验。
- **停止和回退**。待审用 `reject`，活动连接用 `revoke`，长期停用另吊销设备或禁用主体并撤销该账户 SSH 登录。撤销阻止后续请求与未通过最终复核的结果，无法追回已交给内核或 SSH 的字节。空闲撤销无推送，下一次请求拒绝或等到截止关闭。断线感知取决于 sshd 向子进程传递 EOF，网络静默时仍由截止时间兜底。等待前台进程退出，不再执行 `serve` 即保持关闭。异常退出若报 `runtime_busy`，先核实旧进程、目录归属和路径，再人工处理对应 `/run/moss-ssh-read-UID`。回退时停用专用模板与登录授权，结束在线连接，恢复审核过的 P2B 二进制，保留当前身份库、策略和最新吊销记录。无需迁移或恢复历史快照。
- **未来 ServiceLink 接口**。独立实现受信主机与服务绑定的保存、核对及换钥流程，系统密钥库签名接口，严格的挑战解析和时间检查，展示审批等待、实际授权和期限，单请求读写、错误分类、取消与断线重证。样例只接受测试程序生成的精确 JSON 编码顺序，正式客户端应严格解析对象并拒绝重复、额外字段。尚无图形界面、管理证书、HTTPS、自动重连授权或写入执行器。

### 在可丢弃的 Linux 上隔离验收

将 [test-transport.sh](deploy/test-transport.sh)、[test-transport.pl](deploy/test-transport.pl)、[无图形设备样例](deploy/read-device.pl) 和 [模板](deploy/device-sshd.conf.example) 放在同一目录。只从 Bash 包装脚本启动。依赖 P2B 验收工具、GNU coreutils、Perl 的 IO::Socket::INET、File::Temp、POSIX。真实回环模式额外需要 iproute2 及已安装的 OpenSSH 客户端、ssh-keygen、支持 `-i` 的 sshd。需要 root、私有挂载、网络、PID 命名空间和私有 proc，任一步不可用就失败退出，禁止改为宿主网络或关闭对端身份检查。

```sh
export CARGO_TARGET_DIR="$PWD/target/service-agent"
cargo build --offline --locked -p mossctl --target x86_64-unknown-linux-musl --release
ctl="$CARGO_TARGET_DIR/x86_64-unknown-linux-musl/release/mossctl"
sudo bash tools/mossctl/deploy/test-transport.sh --loopback-ssh "$ctl"
# 以下两条独立选择，不计入真实 SSH 联调
sudo bash tools/mossctl/deploy/test-transport.sh --pipes "$ctl"
sudo bash tools/mossctl/deploy/test-transport.sh --cleanup-check "$ctl"
```

| 模式 | 实际覆盖 |
| --- | --- |
| `--loopback-ssh` | 临时 sshd 配置和合成账户，只启用隔离网络的 lo。逐连接在 `127.0.0.1` 分配临时端口，用 `sshd -i` 处理单条连接。验证最终强制命令策略、错误主机密钥拒绝及全套设备流程。缺少 OpenSSH 时退出 3，无自动降级 |
| `--pipes` | 通过 Unix socketpair 模拟 SSH 字节流。检查主机指纹绑定、真实强制命令、独立审批和设备签名，不包含 SSH 握手或主机密钥认证 |
| `--cleanup-check` | 在模拟传输待审、子进程和套接字仍存在时注入指定失败，外层仅在收到预期退出码 73 后判定成功 |

所有模式在私有 tmpfs 中准备 `/run`、`/etc`、`/var/lib`、`/var/log`、`/tmp`、`/home` 和 `/root`，屏蔽 logger 与 systemctl。正常退出、失败或超时均随 PID 和挂载命名空间回收。使用不同 UID 的模拟设备、SSH 账户、P1 Agent 和真实 worker，模拟 socket activation 和服主人工核对。全套流程检查断连、重连、跨入口重放、超时、大帧、提前自批、拒批、两设备隔离、越界零派发及在途撤权。状态与日志来自模拟实例。P1 回归只模拟其强制命令环境。未验证真实 systemd、journal、游戏健康和外部 SSH 环境。

<a name="local-drill"></a>

## MS-P2C · 本机单实例更新申请与独立审批演练

**默认关闭，仅演练。** 服主显式建立合成样本库，每次启动 `serve` 只接收一份申请。设备提交后可以退出。服主另开本机 CLI 核对计划、单独决定，之后可独立复核一次。演练只读策略、配对状态和合成样本，不访问实例目录，不连接 worker、执行器、systemd 或玩家服务。没有执行队列、常驻服务、网络端口、真实更新包、解压、启停、备份恢复或 Shell 操作。

### 身份与权限

| 参与方 | 操作和边界 |
| --- | --- |
| 服主 | 只有真实和有效 UID 都是 0 的本机 `mossctl auth drill` 进程可初始化、开放一次申请、查看或决定。服主仍是 P2A 的本机信任根。查看记录表明 root 调用过 `show`，无法证明人看过内容。系统无法识别同一自然人同时控制设备和 root，需分别保管凭据、分开操作和审查日志 |
| 申请设备 | 服主在本次 `serve` 中选择专用常规 UID 1000–59999。每次检查排除策略里登记的所有 P1 Agent UID。设备还需持有已配对的 Ed25519 私钥。核验已批准配对、公钥指纹、主体与设备修订、启用状态、时间及两份授权的交集。两者均需允许 `update.request` 且无显式拒绝，只能指向一个已登记且获准的实例。即使有服务级授权，也不能省略目标 |
| 只读入口 | P1、P2B 和 P2T 不接受演练指令或演练帧。旧会话 ID、只读签名、旧批准、`approval.decide` 和 `update.deploy` 均不能代替独立服主决定。演练不会签发会话或部署凭据。不要复用 SSH、worker、游戏或 sudo 账户，不要转发设备套接字 |

### 服主操作顺序

先按 [P2A](#local-auth) 登记主体，邀请并核对设备。在主体、邀请和设备批准三处都保留目标实例的 `update.request`。以下示例假定已登记 `survival`，专用设备 UID 为 51001。`--json` 输出一行，省略时缩进显示。只在隔离测试环境使用本阶段入口。

```sh
mossctl auth drill --help
sudo mossctl auth drill init --json                  # 首次一次，只生成样本和空任务库
sudo mossctl auth drill serve 51001 --json           # 终端一，前台接收一条连接

# 设备按下节提交并断开。终端二由本机服主独立操作
sudo mossctl auth drill list --json
sudo mossctl auth drill status "$task" --json        # task 取自 taskId
sudo mossctl auth drill show "$task" --json          # 逐项核对，取本次 digest
sudo mossctl auth drill approve "$task" "$digest" --json
# 如决定拒绝，改用以下命令
# sudo mossctl auth drill reject "$task" "$digest" --json
# 待审或已批且未消费时可取消
# sudo mossctl auth drill cancel "$task" --json
sudo mossctl auth drill check "$task" "$digest" --json
sudo mossctl auth drill status "$task" --json
```

`list`、`status` 不会标记已查看。`show` 返回 `{task,plan,digest,decision}`，仅在待审期记录查看时间和对应摘要。核对用途、申请人和设备、服务与实例映射、两份材料、预期变更、风险、回退和截止时间后再决定。`approve` 和 `reject` 都要求同一任务且摘要与已查看的计划完全相等。收到 `review_required` 时重新核对，禁止自动取摘要审批。设备侧没有查看完整计划、批准、拒绝或复核的帧。

### 本机设备协议

设备只连 `/run/moss-drill-51001/device`。目录 root `0711`，套接字指定 UID `0600`。双方校验 `SO_PEERCRED`，设备应确认服务端 UID 为 0。监听等待 30 秒，接受后移除监听，首帧和证明各限 15 秒。每帧 UTF-8 JSONL，含 LF 的输入最多 2048 字节，输出最多 16384 字节。先等挑战，再提交一次证明。提前发送、半关闭、超限、未知字段、重复关键字和失序都会结束本次连接。等待输入时不持有事务锁。

以下各行按收发顺序摘录。ID、时间、证明与摘要为占位示例，禁止把真实签名或挑战写入日志。

```jsonl
{"op":"propose","serviceId":"svc-…","deviceId":"dev-…","instance":"survival","channel":"sandbox","candidate":"demo-a","expiresAt":1900000300,"idempotencyKey":"0123456789abcdef0123456789abcdef"}
{"ok":true,"data":{"stage":"challenge","messageHex":"…","proofUntil":1900000015}}
{"op":"prove","signature":"…"}
{"ok":true,"data":{"taskId":"drill-…","phase":"awaiting_approval","drillOnly":true,"deployed":false}}
```

1. `channel` 只取字符串 `sandbox`，`candidate` 只取 `demo-a` 或 `demo-b`。`expiresAt` 是不含端点的 Unix 秒，须晚于当前时间，最长 900 秒且不得超过任一授权截止。`idempotencyKey` 为客户端新生成的 32 位小写十六进制非秘密关联键，全库唯一。不接收客户端自报的摘要、UID、角色、路径、URL 或动作。
2. 服务从私有样本计算提案。挑战的 `messageHex` 解码后是 **18 行 ASCII**，单 LF 分隔，末尾无 LF。顺序为 `moss-local-update-drill-v1`、`serviceId`、`principalId`、`deviceId`、`fingerprint`、`principalRevision`、`deviceRevision`、内核 UID、`update.request`、`instance`、`sandbox`、候选引用、`idempotencyKey`、`expiresAt`、计划摘要、签发时间、`proofUntil`、随机 nonce。数字为规范十进制，指纹、摘要、nonce 各 64 位小写十六进制。`proofUntil` 取签发后 15 秒和提案截止中较早者。
3. 设备须核对用途、预置服务、配对信息、UID、权限修订、本人申请的所有字段、编码和时间窗，在设备端用配对私钥对完整原始字节签名。只送出 128 位小写十六进制 Ed25519 签名。服务每次连接只允许一次尝试，验签后重新计算全部绑定。挑战、签名和私钥不落任务库。
4. 提交落盘后才回执。断线时如不确定结果，可在有效期内请服主重新启动同 UID 入口，使用原参数、原绝对截止和原键重新证明。相同摘要返回原任务及当前阶段，不重复创建或恢复批准。复用键但内容变化返回 `idempotency_conflict`。失效、过期或撤权后由服主按 ID 查询，重新申请需新键和新证明。

### 计划、决定与未来 ServiceLink 只读视图

`init` 在独立的 `/var/lib/moss-control-drill` 中创建 `baseline.json`、`demo-a.json` 和 `demo-b.json`。样本只含四个固定顺序的整数，紧凑 JSON，无尾换行。例如基线为 `{"schema":1,"revision":1,"rules":1,"assets":1}`。样本最多 256 字节，schema 固定为 1，其他值为 1–65535。候选的 revision 必须较高，rules 或 assets 至少一项有差异。额外字段、非规范编码、目录、链接或不可读文件均拒绝。不得将真实材料放入此目录。

| 来源 | 展示和核对的字段 |
| --- | --- |
| `list[]`、`status` 或 `show.task` | `taskId` 为 `drill-` 加 32 位小写十六进制。展示 `phase, instance, createdAt, updatedAt, expiresAt, reviewedAt, decidedAt, consumedAt, result`。未发生的时间为 null。始终突出 `drillOnly=true`、`deployed=false` |
| `show.plan` | `purpose, action, uid, principalId, principalRevision, deviceRevision, fingerprint`。`request` 含设备提案中除 `op` 外的全部字段。`mapping` 是服务根据完整实例登记计算的 SHA-256，隐藏具体路径、单元和端口 |
| 材料与影响 | `baseline, candidate` 是解析后的样本，`baselineSha256, candidateSha256` 对应各自完整文件字节。`changes` 列出变化的计数项。`risk=simulated_restart_required` 模拟重启风险，`downtimeSeconds=0` 表示本次演练不停服。`rollback=discard_on_mismatch_keep_synthetic_baseline` 表示不一致时丢弃提案、保留合成基线 |
| `show.digest`、`show.decision` | 摘要覆盖整个 `plan`。递归按 ASCII 键升序排列对象，数组保序，紧凑 UTF-8 JSON，无尾换行，计算 SHA-256 小写十六进制。`decision` 为 null 或 `{at,digest,approved}`。未来入口只展示经授权的投影，不根据摘要、任务 ID 或演练决定提供部署按钮 |

### 状态、持久化与恢复

| 状态 | 允许的下一步 |
| --- | --- |
| `awaiting_approval` | `show` 后可批准至 `approved` 或拒绝至 `denied`。也可直接取消至 `cancelled` |
| `approved` | 仅可取消或由服主显式执行一次 `check`。重复批准拒绝，不自动开始复核 |
| `checking` | 消费标记已原子落盘。在同一组锁内重读时钟和样本，按当前授权、修订和映射重新构造计划。成功落盘进入 `completed`，输出“演练完成，未部署”。进程中断后下一次事务只会转到 `interrupted` |
| 其他终态 | 超时 `expired`，已观察到撤权、实例替换、材料改变或不可用等为 `invalidated`。所有终态均不可恢复批准。需要新演练时使用新键重新申请 |

- **事务与撤权**。按 P1 配置目录共享锁、P2A 身份库独占锁、演练库独占锁的固定顺序获取。策略忙时直接失败，两个库各限约 500 毫秒等锁。身份库只读，保留 schema 1。每次演练事务重新检查未完成任务，等待审批、设备输入和 journal 投递时不占锁。无后台计时器或撤权推送。禁用主体、重新授权或吊销设备会改变修订，立即重授也无法使旧提案通过。映射和样本按当前内容复核，两个检查点之间原样改回的变化无法观察。维护时先取消任务，避免并发替换样本。
- **存储**。演练目录 root `0700`，稳定的 `lock` 文件、样本和 `tasks.json` 均为 root `0600` 单链接普通文件。独立快照 schema 1，最多 1 MiB、128 个任务和最近 256 条审计。每次读写校验版本、校验和、服务 ID、计划摘要、查看和决定、时间与状态关系，重建并检查任务 ID 和全库幂等键唯一性。满库返回 `task_capacity`，保留原键、查询、决定及撤权，不自动删除终态或重置库。需由服主停用后审查归档，当前无在线扩容或清理指令。
- **失败处理**。同目录临时文件先同步文件，再原子替换并同步目录。写入消费标记前失败不会开始复核。标记已落盘后即使终态写入失败也不再复用。收到 `commit_failed`、`commit_uncertain` 或丢失回包时先重新查 `status`，不要自动重试批准或复核。系统时间早于身份库或任务库已见时间会返回 `clock_rollback`。修正系统时钟后复查。损坏、丢失、权限不安全、服务不一致或不支持的版本均停止处理，保留现场人工核验。`init` 不覆盖已有目录。校验和不能防止受信 root 篡改或整体回滚快照，不要用旧备份覆盖已消费记录。
- **审计**。`moss.auth.drill.*` 记录来源、主体或设备、关联目标、时间、结果和固定原因码。任务 ID 可关联冻结计划和决定。只在内核 UID 已核对的设备流发送挑战。私有库不存原始帧、证明、环境、玩家数据或私有路径。可落盘的业务事件随任务提交，非法帧、锁或存储失败等只能尽力投递 journal。`journalWarning=audit_delivery_failed` 表示外部投递失败，不能据此判断事务未提交。
- **停用和回退**。停止发起 `serve`，等原前台进程退出，按 `list` 取消未消费的开放任务，必要时另用 P2A 吊销设备或禁用主体。异常遗留 `runtime_busy` 时由服主核实旧进程已退出和目录属主后人工处理相应的 `/run/moss-drill-UID`。保留最新身份、策略及演练记录，回退到已审查的 P2T 版本即可，无需迁移旧库、调整 SSH 或恢复游戏文件。演练批准永远不能导入未来真实执行器。

### 隔离验收

仅在可丢弃的 Linux 环境运行。把 [Bash 入口](deploy/test-drill.sh)、[设备与服主测试](deploy/test-drill.pl) 和 [配对助手](deploy/read-device.pl) 放在同一目录。需要 root、静态 musl 二进制、Bash、util-linux 的 unshare / mount / umount / setpriv、coreutils、sed、OpenSSL 3、Perl 及 File::Temp、IO::Socket::UNIX、IO::Select、IPC::Open2、Socket。需要可用的 PID、挂载和网络命名空间、私有 proc、tmpfs、只读绑定挂载，以及可供屏蔽的 `/usr/bin/logger` 和 `/usr/bin/systemctl`。不直接运行 Perl 文件。隔离步骤失败立即退出，无宿主模式。

```sh
export CARGO_TARGET_DIR="$PWD/target/service-agent"
cargo fmt --check -p mossctl
cargo test --offline --locked -p mossctl -- --test-threads=1
cargo clippy --offline --locked -p mossctl --all-targets -- -D warnings
cargo build --offline --locked -p mossctl --target x86_64-unknown-linux-musl --release
ctl="$CARGO_TARGET_DIR/x86_64-unknown-linux-musl/release/mossctl"
sudo bash tools/mossctl/deploy/test-drill.sh "$ctl"
```

脚本在私有挂载中屏蔽宿主配置、授权库、运行目录和系统命令。两个临时非 root UID 独立配对并保管不同权限的密钥，真实 root CLI 进程模拟服主查看和决定。覆盖断线、旧证明、自批、越界、并发、过期、撤权重授、替换材料、真实只读挂载写入失败、状态损坏和满库。以只读实例挂载、哨兵校验和及 worker 套接字零连接检查无真实派发。另由 Rust 测试覆盖消费后中断、时钟回拨、重复索引等。CLI 进程重开模拟重启，未测试整机断电、真实 SSH、外部 journal 留存或线上实例。
