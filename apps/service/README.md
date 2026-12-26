# Moss Service

面向服主的 Windows 桌面应用。它是独立进程，使用独立的应用标识和安装目录，与玩家启动器分别安装。服务端仍是已有的 `mossbridge-server`。使用独立应用监测并管理已配置的 systemd 服务，无需新增公网端口或安装后台代理。

## 添加服务器

1. 本机安装 Windows OpenSSH 客户端。远端需要 Linux、sh、awk、df 和可读的 /proc。查看服务状态还需要 systemd。建议使用仅有查看权限的普通账户。
2. 先在系统终端用 OpenSSH 连接该地址和端口，通过可信渠道向主机管理员核对指纹后再信任。若主机身份变化，先核实变更原因。应用不会自动接受新指纹。
3. 填写主机名或 IP、SSH 端口、用户名和两项 systemd 单元名。私钥只填写用户目录 `.ssh` 下的文件名，留空使用默认密钥或 ssh-agent。带口令的密钥需先加入代理。应用仅支持公钥认证，不加载 SSH 配置别名、跳板、端口转发或密码。
4. 点击「保存并连接」。连接参数保存在本机独立 WebView 存储，移除记录不影响远端。再次启动会恢复上次选择的服务器并自动采样，也可在顶栏下拉列表切换服务器。

首次启动可选用本机应用配置目录下的 `initial-server.json` 预填表单。Windows 路径为 `%APPDATA%\com.mossbridge.service`。示例只包含连接参数，不要放密码、令牌或密钥内容。文件由本机管理员管理，移除界面中的服务器记录不会删除此文件。

```json
{
  "name": "生存服",
  "host": "mc.example.org",
  "port": 22,
  "user": "monitor",
  "identity": "example_ed25519",
  "game": "minecraft.service",
  "update": "mossbridge-update.service"
}
```

## 工作区和导航

主窗口采用左侧功能栏。「概览」显示系统资源和 systemd 状态，「控制台」显示独立的 systemd 日志并提供服务操作，「采样历史」单独展示最近 20 次采样。切换页面保留本次连接的数据，不重复连接。顶部选择服务器，重启后会保留所选服务器。连接设置通过左下角打开。

## 控制台和快捷操作

打开服务器后，控制台读取所选 systemd 单元最近 180 行日志，也可通过 SSH 本机隧道连接 Minecraft RCON。输入 Minecraft 命令后点击「执行命令」，普通聊天文字点击「发送到游戏」，应用会包装成 Minecraft say 命令。RCON 密码只驻留在当前控制台组件内存，不保存到服务器配置或 localStorage。

游戏服务器需在 server.properties 中启用 RCON、设置 rcon.port 和 rcon.password，SSH 登录用户还需能连接远端回环端口。隧道只绑定本机回环地址，无需开放公网 RCON 端口。服务器配置可指定端口，旧配置默认 25575。协议已通过隔离本机模拟测试，尚未向测试服务器发送命令。

控制台提供启动、停止和重启三个快捷操作。操作前会在页面内显示确认条，游戏服务直接依赖 Moss Server 时会明确提示可能连带停服。服务名只能来自当前连接配置，远端脚本使用固定的 `systemctl` 子命令。操作完成后会重新读取日志和服务状态。

## 指标和边界

- 每次采样建立一次独立 SSH 连接，通过标准输入运行固定的只读脚本。连接超时 8 秒。若握手时连接被关闭、重置或超时且尚无采样输出，使用原主机名和严格指纹校验重试一次，整个操作最长 18 秒。认证和指纹错误不重试。默认手动刷新，可选每次完成后再等 30 秒、1 分钟或 5 分钟。页面隐藏时暂停定时刷新，采样失败后恢复手动刷新。
- 只在当前服务器会话中保留最近 20 条采样。切换服务器或退出会清空采样。打开连接设置不结束当前会话。CPU 来自两次系统计数之差，内存按总量减可用量计算，根分区占用率按已用量除以已用量与可用量之和计算。
- 服务内存来自 systemd 的 MemoryCurrent，并非 JVM 堆。运行中仅代表服务进程状态，不表示玩家能进服。缺少数据时显示未知。对游戏单元的 Requires、BindsTo、PartOf 进行直接关联提示，不能据此排除其他间接停服风险。
- 控制台命令限于 Minecraft RCON。桌面端通过经过主机指纹校验的 SSH 本机隧道连接 RCON，密码仅驻留在当前页面内存。测试使用本机模拟 RCON，尚未对授权测试服务器发送命令。文件传输和远程升级暂未提供。

## 从仓库根目录构建

使用仓库已有的 Rust、pnpm 和 Tauri 依赖。前端预览不连接服务器。

```powershell
pnpm install --frozen-lockfile
pnpm service:build
cargo test -p moss-service --locked
pnpm service:tauri build --no-bundle -- --locked
pnpm service:tauri bundle --no-sign --bundles nsis
```

在 Node 可解析 Playwright 且无头 Chromium 可用时，执行 `node apps/service/tests/smoke.mjs` 验证合成连接与界面。按需指定 `MOSS_TEST_CHROMIUM`。真实接入用例默认跳过，仅在获授权的测试机上运行。设置以 `MOSS_TEST_` 开头的 HOST、PORT、USER、IDENTITY、GAME、UPDATE 六个环境变量后，执行 `cargo test -p moss-service --locked live_sample -- --ignored --nocapture`。该用例预期两个服务均在运行，游戏直接依赖更新服务。不要将测试配置或私钥加入仓库。
