# 单设备测试服的只读入口

这组文件只适用于已由服主登记的 Windows 测试站。现有 `mossctl` 保持默认关闭。独立单元通过本机 Unix 套接字按需启动，不建立新的 TCP 监听，也不修改 sshd 全局配置。默认生产部署不安装此入口。

## 连接流程

1. 专用非特权用户 `moss-read-link` 不属于管理、游戏或 Agent 组。密码锁定，主目录与唯一的 authorized_keys 由 root 持有，强制 `restrict,command="/usr/local/bin/mossctl device-ssh"`。只允许独立的试用登录公钥。登录 shell 为 root 持有的 `/usr/local/lib/moss-link/gate.py`，不得设为通用 shell。要求 sshd 允许公钥、禁止隧道与用户环境，未配置其他受信登录渠道。
2. `gate.py` 验证固定命令、无原命令、无 PTY。连接 `moss-test-link.socket` 等待本机代理就绪，随后只执行 `mossctl device-ssh`。入口只有一个并发槽位。
3. `moss-test-link@.service` 从 systemd 继承该连接。`/usr/local/lib/moss-link/owner.py` 校验内核对端 UID 和服主预置的有效期，按需启动单次 `auth ssh-read serve`。设备证明通过后，独立按 `list → show → approve/reject` 流程复核提案及摘要。批准只对当前连接生效。密钥持有证明、撤权、到期、实例映射和低权限 worker 仍由 mossctl 验证。
4. 服务端策略 `/etc/moss-link/station.json` 限 root，目录 0700、文件 0600。仅保存服主独立确认的 `uid`、`from`、`until` 与 `binding`。时间为 Unix 秒，测试授权 30 天，剩余时间不足完整的 300 秒时拒绝新申请。绑定字段与 [策略测试](test_policy.py) 一致，包含服务、主体、设备、设备指纹、两项初始修订、SSH 主机公钥摘要、实例及其配置摘要、入口和只读权限。使用服务端可信的注册结果及配置生成，禁止从来访提案学习。具体绑定、邀请和登录材料不得纳入仓库。

## 停用与撤权

服主在服务器本机执行 `mossctl auth principals disable link-station --json` 可禁用测试主体，后续读取将被拒绝。需要永久撤销设备时用 `mossctl auth devices list --json` 在本机核对该主体后运行 `mossctl auth devices revoke DEVICE --json`。不要公开命令的输出。

`systemctl disable --now moss-test-link.socket` 停止接纳新会话。已接纳的会话仍须撤权或等待到期。完整退役时还需移除该专用登录授权和账户，核对无活动会话后移除独立单元、脚本和测试策略。不要恢复旧身份库覆盖后续撤销记录。单元异常退出如残留运行目录，先确认代理已退出并核对归属，避免影响其他设备。

运行 `python -B tools/mossctl/deploy/station/test_policy.py` 可离线验证策略。完整验证需在已经配对的本机运行 [ServiceLink 的无窗口检查](../../../../apps/servicelink/README.md)。
