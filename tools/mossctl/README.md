# Moss Service 服务端管理入口

`mossctl` 是 [Moss Service 设计](../../docs/moss-service-design.md) 的第一批 Linux 实现。它在现有 Minecraft 和 `mossbridge-server` 旁边工作。当前能登记实例、查看状态和脱敏事件、授予或撤销 Agent 的只读权限。游戏进程、玩家协议、世界、发布目录和防火墙继续由原有系统管理。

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

本阶段未提供 ServiceLink 设备配对、更新申请及审批、启停、备份恢复、入服策略切换、端口接管和 AI 调用。旧版管理脚本的写入口仍独立存在，必须与 Agent 账户隔离。
