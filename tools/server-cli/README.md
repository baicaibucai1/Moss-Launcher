# Moss Server CLI

使用 `serve --server-id <uuid>` 可额外启用只读 `GET/HEAD /v2/server`。不传此参数时返回 404。详见 [双端验证与协议范围](../../docs/protocol/README.md)。此开关不改变现有账户模式或公开文件权限。

Moss 启动器项目的正式服务端组件。它把一份客户端文件目录转换成可校验的更新清单，通过 HTTP 提供更新文件、整合包目录和服务端账户 API。

服务端和客户端共享 [`mossbridge-protocol`](../../crates/mossbridge-protocol/src/lib.rs) 中的清单/账户数据结构、路径规则和 URL 校验。Linux 发布产物是静态 musl 单文件，不依赖 Python、JVM 或其他运行时。

清单同步协议见 [`docs/server-sync.md`](../../docs/server-sync.md)；账户 API 见下文。

验证服务发现、邀请注册和游戏登录时，参见[隔离联调步骤](../../docs/server-integration.md)。

## 增量发布和流量设置

`mossbridge-server publish --dir ./realm` 遍历当前文件列表，使用 `.admin/publish-v1.json` 中的大小、修改时间与系统变更信息复用 SHA-256，核对发布副本并只写入缺失或损坏的内容。输出中的命中数包含发布后校验。文件删除后会从新清单移除，旧版内容仍保留，避免中断进行中的下载。索引仅用于可信的本地项目，不能替代完整校验。使用时间精度较低的共享盘、迁移文件或怀疑索引有误时，使用 `publish --dir ./realm --full` 重算。独立的 `verify` 和 `doctor` 仍完整读取发布文件。

客户端按 ETag 重新验证清单，未变化时服务端返回 304。多个请求共享同一份清单数据。更新文件和整合包使用同一组下载名额，默认最多并发 8 个、带宽不限。超出名额返回 503 和 `Retry-After: 2`。清单、健康检查、账户请求和 HEAD 不使用下载名额。总连接上限仍为 64。

在项目 `mossbridge.json` 的顶层加入以下字段后，下一次启动更新服务生效。示例为 4 个并发下载共享 2 MiB/s。

```json
"limits": { "maxDownloads": 4, "bandwidthKib": 2048 }
```

`maxDownloads` 可设 1–48，`bandwidthKib` 为 0 或至少 64，单位 KiB/s。独立目录模式使用 `serve --root ./public --max-downloads 4 --bandwidth-kib 2048`。

### 定时备份和恢复

```bash
mossbridge-server backup --dir ./realm --keep 7
mossbridge-server backup --dir ./realm --every-minutes 60 --keep 7
mossbridge-server backup --dir ./realm --world-stopped world --keep 3
```

第一行执行一次。第二行是单独的常驻命令，立即执行后每隔指定分钟再检查，间隔可设 5–43200 分钟。在同一次定时进程中，源文件和上次备份均未变化时跳过。备份范围为 `server/` 中的 mods、config、defaultconfigs、kubejs、scripts、server.properties、白名单、管理员及封禁列表。不包含游戏世界、启动器账户库或皮肤。

第三行仅在确认 Minecraft 服务端已停止后执行。把 `world` 替换成含 level.dat 的存档目录名。最近还有采样时会拒绝执行，没有采样也不能证明已停服。世界备份不能定时执行。

文件位于私有的 `.admin/backups/`，可能包含密钥和玩家信息，不应放入公开目录。ZIP 使用存储模式以降低 CPU 消耗。写完会读回校验，成功后才清理同一类别下超出保留数的 Moss 备份，默认 7 份，可设 1–365 份。不同世界分别计数。恢复前先停服、备份现状，再将 ZIP 解压至独立目录，检查其中的 `server/` 内容后替换相应目录。

## 运行概览、公告和模组管理

以下示例使用已初始化的项目。中文菜单的 13、14、15 分别打开运行概览、模组清单和本机面板。

```bash
mossbridge-server dashboard --dir ./realm
mossbridge-server announcement set "今晚 22:00 维护" --dir ./realm
mossbridge-server announcement show --dir ./realm
mossbridge-server announcement clear --dir ./realm
mossbridge-server mods list --dir ./realm --json
```

以上命令支持在结尾加 `--json`。概览查询项目配置中的 Minecraft 地址，显示服务器返回的玩家样本。游戏服不可达时仍可管理本地项目。公告为 1 至 1200 字纯文本，保存在 `public/announcement.json`。更新服务实时读取，公开接口为 `GET /v1/announcement`，无公告时返回 404。启动器首页每分钟检查一次，也可以手动刷新。

### 可选的游戏性能采样

使用 Minecraft 1.21.1 和 NeoForge 21.1.268 起的 21.1 版本时，可在停服后将 `moss-performance-1.21.1-neoforge-1.3.0.jar` 放入项目的 `server/mods/`，以 `server/` 为工作目录启动游戏服务端。该模组独立于登录桥，玩家无需安装。

默认记录每个采样窗口内从刻开始事件到结束事件超过 50 ms 的次数、峰值和已加载区块数，跳过实体扫描。运行 `mossbridge-server diagnose --dir ./realm` 请求 60 秒详细采样，约 20 秒后刷新概览。按维度显示样本中实体最多和区块最多的维度，实体遍历总上限 20,000，截断时数字仅为下限。统计用于缩小排查范围，不能直接确定卡顿原因。

每约 10 秒覆盖 `server/moss-performance.json`。使用 `mossbridge-server dashboard --dir ./realm` 查看概览，或在本机面板点击「刷新」。面板最多保留最近 12 次不同样本的 MSPT 和堆占用趋势。超过 30 秒、超过 4096 字节或格式异常的样本会被忽略。面板不轮询，未安装时仍可使用其他管理功能。

加 `--json` 可读取 `performance` 字段。为兼容已有脚本，JSON 概览还会生成完整的模组清单，大型整合包请避免频繁调用。详见[采样方法和限制](../../docs/performance.md)。

### 服务端模组升级与回滚

将 Minecraft 服务端放在项目的 `server/` 下，已安装模组放在 `server/mods/`，可信新版放在 `incoming/`。两个目录与客户端发布源 `client/` 分开。先自行停服并备份世界，再执行下列命令。将最后一行的摘要替换成清单中对应历史版本的完整 SHA-256。

```bash
mossbridge-server mods update example.jar example-new.jar --stopped --dir ./realm
mossbridge-server mods list --dir ./realm --json
mossbridge-server mods rollback example.jar <历史版本摘要> --stopped --dir ./realm
```

`--stopped` 表示服主已确认停服。CLI 不管理游戏进程。更新校验 JAR、模组 ID、元数据类型和文件摘要，保留原文件名。旧文件按摘要存入 `.admin/versions/<文件名>/`，由服主维护磁盘空间。回滚仅恢复选中的 JAR。请另行核对游戏版本、依赖、世界格式和配置兼容性。需要同步给玩家时，单独更新客户端发布源并执行 `publish`。

### 本机 Web 管理面板

通过运行环境为面板单独提供 `MOSSBRIDGE_ADMIN_KEY`，使用 24 至 256 个可见 ASCII 字符的随机值。不要复用玩家访问密钥。启动后用浏览器打开终端显示的地址，输入该密钥。

```bash
mossbridge-server panel --dir ./realm --port 38481
```

面板仅监听 `127.0.0.1`，提供概览、公告、账户启停、发布清单校验、模组更新与回滚。刷新页面需重新输入密钥。请勿将管理端口接入公开反向代理。远程管理可通过 SSH 本地端口转发，保持两端端口一致。玩家使用的 `serve` 服务不提供管理接口。

### 运行时资源占用

`serve` 空闲时阻塞等待连接，不使用定时 accept 轮询。请求 worker 会在短时间内复用，最多同时处理 64 个连接，超出上限会被丢弃。账户公开资料和签到榜使用短时只读缓存，账户认证、停用和写入仍读取最新文件。

管理面板首次刷新只读取运行概览。服务端模组的 SHA-256、依赖识别和历史版本扫描改为点击「扫描模组」后执行，避免大整合包在每次刷新时重复占用 CPU 和磁盘。

## 服主管理命令

在空目录中初始化项目。下面的例子使用 Minecraft 端口 35383，更新服务默认使用下一个端口 35384，默认只监听回环地址。

```bash
mossbridge-server init --dir ./realm --server mc.example.com:35383
# 编辑 realm/mossbridge.json，并将要分发的客户端文件放进 realm/client/
mossbridge-server publish --dir ./realm
mossbridge-server verify --dir ./realm --json
mossbridge-server doctor --dir ./realm
mossbridge-server serve --dir ./realm
```

- `init` 创建稳定的 serverId、配置文件和 client、public、packs、accounts 目录。再次运行会拒绝覆盖配置。服务端和管理命令应使用同一个系统用户。
- 编辑配置中的 name、packVersion、minecraft、loaderKind 和 loaderVersion。NeoForge 可用 `"loaderKind":"neoforge"`。更改服务监听地址、账户模式、服务器发现信息或独立整合包目录后重启更新服务。
- `publish` 从 client 生成 public 并复核本地文件。更新清单可在线发布。独立的 .mrpack 仍使用 `pack` 生成。运行库、启动器事务目录和 mods 下的 .disabled 文件默认排除，资源包内的 assets 目录保留。
- `inspect` 用于查看清单。已有发布目录可直接执行 `verify --root ./public --json`，它检查 revision、统计、大小和 SHA-256，失败返回非零。外链仅校验 URL，不下载文件。
- `doctor` 检查配置、清单一致性、账户存储及目录布局，提示非标准发现端口。它不验证公网 TLS 或 Minecraft 登录。远程客户端要求 HTTPS，请在更新服务前部署可信 HTTPS 反向代理。
- 从另一终端执行 `status --dir ./realm` 或 `status --addr 127.0.0.1:35384` 检查更新服务的 HTTP 健康状态。游戏进程需单独检查。

### 中文交互式管理菜单

使用项目目录启动交互式菜单，不指定 `--dir` 时使用当前目录：

```bash
mossbridge-server menu --dir ./realm
mossbridge-server menu
```

菜单复用现有项目管理命令及参数校验，提供 `init`、`status`、`doctor`、`publish`、`verify`、`serve`、`account` 和 `invite` 操作。可输入菜单编号，也可直接输入命令，例如 `init mc.example.com:35383`、`status --addr 127.0.0.1:35384`、`account disable <账户ID>` 和 `invite create 48`。

- `init`、`publish`、账户启用/停用、邀请创建/撤销以及启动更新服务前必须输入 `y` 或 `yes` 明确确认。直接回车或其他输入会取消并返回菜单。
- `verify`、`doctor`、`status`、账户列表和邀请列表可直接执行。操作失败或输入无效时会显示原因并返回菜单。
- 输入 `0`、`q`、`quit`、`exit` 或 `退出` 可退出。标准输入结束（EOF，终端中通常为 Ctrl-D，Windows 控制台为 Ctrl-Z 后回车）会安全退出，不执行后续操作。
- 菜单只负责导航、补全参数和确认，实际执行仍使用原有项目命令，不改变非交互命令的参数格式和行为。

### 管理账户和注册邀请

```bash
mossbridge-server account list --dir ./realm
mossbridge-server account disable <账户ID> --dir ./realm
mossbridge-server account enable <账户ID> --dir ./realm
mossbridge-server invite create --hours 24 --dir ./realm
mossbridge-server invite list --dir ./realm
mossbridge-server invite revoke <邀请ID> --dir ./realm
```

上述命令也支持用 `--accounts-dir` 代替 `--dir` 直指旧部署的账户目录。停用会拒绝后续账户认证和重新绑定，已进入游戏的玩家不会被踢出。Minecraft 侧强制准入仍需登录桥。

邀请码适用于已设置 `MOSSBRIDGE_ACCESS_KEY` 的服务。在服务进程的环境里设置密钥后重启服务，managed 模式强制要求该配置。未设置密钥时，原有开放注册逻辑仍生效。通过 HTTPS 将邀请码作为 `POST /v1/accounts/enroll` 的 Bearer 值提交，注册成功后仅消费一次。邀请码本身无法读取整合包。兑换成功后，启动器使用该账户的设备令牌读取目录和下载文件。停用账户或换绑后，旧设备令牌失效。邀请码只在创建时显示，期限为 1 到 8760 小时，默认 24 小时。撤销已兑换的邀请不会停用账户，请直接使用 account disable。这里提供的是 V1 注册邀请，不代表已实现 V2 会员认证。

## 构建

Windows 或本机调试：

```powershell
cargo build -p mossbridge-server --release
```

Linux 静态二进制：

```bash
rustup target add x86_64-unknown-linux-musl
RUSTFLAGS="-C linker=$(rustc --print sysroot)/lib/rustlib/x86_64-unknown-linux-gnu/bin/rust-lld -C link-self-contained=yes" \
cargo build -p mossbridge-server --release --target x86_64-unknown-linux-musl
```

产物：

```text
target/x86_64-unknown-linux-musl/release/mossbridge-server
```

可以把二进制复制到任意相同架构的 Linux 服务器。`file` 应显示 `statically linked`。

上面的命令使用 Rust 工具链自带的 `rust-lld` 和 self-contained 链接，不需要额外安装 `musl-gcc`。如果目标机已经准备了 musl 交叉工具链，也可以把 `linker` 换成 `musl-gcc`。

## 生成清单

```powershell
target\release\mossbridge-server.exe build `
  --root D:\MossbridgeClient `
  --out D:\MossbridgeUpdate `
  --name "Rhyme MC" `
  --pack-version 1.5.1 `
  --minecraft 1.21.1 `
  --loader-kind neoforge `
  --loader-version 21.1.268 `
  --server play.example.com:25565
```

输出目录结构：

```text
MossbridgeUpdate/
  manifest.json
  files/
    <sha256>/
      mods/...
      config/...
```

`build` 会：

- 计算每个文件的 SHA-256 和大小。
- 生成稳定的 `revision`，客户端可据此判断是否有更新。
- 默认声明 `autoJoin: true`，客户端启动后直接进入服务器；传入 `--no-auto-join` 可改为进入游戏主界面。
- 默认排除存档、日志、截图、崩溃报告和用户选项等本地文件。
- 拒绝符号链接、路径穿越、Windows 保留文件名、大小写冲突以及文件/目录同名。
- 校验服务器地址、加载器类型、外部 URL 和公告字段。
- 使用内容寻址文件路径，并最后原子替换 `manifest.json`。
- 对已存在且哈希正确的内容文件直接复用，损坏时自动修复。

需要排除其他文件时可重复传入 `--exclude`：

```powershell
target\release\mossbridge-server.exe build ... --exclude "*.bak" --exclude "config/private/*"
```

## 外部下载链接

文件可以托管在对象存储或其他下载服务器。传入一个路径到 URL 的 JSON 映射：

```json
{
  "mods/example.jar": "https://cdn.example.com/mods/example.jar",
  "resourcepacks/example.zip": "https://cdn.example.com/packs/example.zip"
}
```

```powershell
target\release\mossbridge-server.exe build ... --links D:\links.json
```

被映射的文件仍参与 SHA-256 校验，但不会复制到清单服务器的输出目录。客户端会把相对 `url` 解析为相对清单地址的路径；绝对 URL 则直接作为下载源。

## 检查清单

```powershell
target\release\mossbridge-server.exe inspect --root D:\MossbridgeUpdate
target\release\mossbridge-server.exe inspect --root D:\MossbridgeUpdate --json
```

## 启动服务

```powershell
target\release\mossbridge-server.exe serve `
  --root D:\MossbridgeUpdate `
  --bind 0.0.0.0 `
  --port 35384
```

服务端口必须是 **Minecraft 游戏端口 + 1**，否则客户端无法自动发现：

```text
https://<server>:<game-port + 1>/manifest.json
```

例如游戏地址是 `mc.example.com:35383`，发布服务就应监听 `35384`。也可以把清单反向代理到 `https://<server>/.well-known/mossbridge.json`。

### 可选的站点 Logo

服主可以在发布根目录（与 `home.html` 同级）放置普通 UTF-8 文件 `logo.svg`。服务每次请求都会重新读取该文件，修改或删除后无需重启：

```text
https://<server>:<game-port + 1>/v1/logo.svg
```

- 仅支持公开 `GET` 与 `HEAD`；`PUT`、`POST` 等方法返回 `405`。文件缺失、非普通文件、符号链接或 Windows reparse point 返回 `404`，无效 UTF-8 或空白文件返回 `415`，超过 64 KiB 返回 `413`。
- `GET` 返回原始 UTF-8 SVG，响应类型为 `image/svg+xml; charset=utf-8`，并附带 `Cache-Control: no-store`、`X-Content-Type-Options: nosniff` 与 `Content-Security-Policy: sandbox; default-src 'none'; style-src 'unsafe-inline'`，禁止脚本执行和外部资源加载；`HEAD` 返回相同响应头但不返回正文。
- 启动器只将 Logo 作为图片显示在已绑定的服务器账户名旁。未提供、无法访问或无法解码时不显示标记。替换文件后重新进入账户页即可查看。建议使用正方形、无脚本、无需外部资源的 SVG，参考[示例](../../docs/logo.svg)。

## 发布整合包目录

实例管理可以从服务端 CLI 获取 `.mrpack` 整合包目录。把一个或多个 `.mrpack` 文件放在单独目录的顶层，然后启用目录接口：

```powershell
target\release\mossbridge-server.exe serve `
  --root D:\MossbridgeUpdate `
  --packs-dir D:\MossbridgePacks `
  --bind 0.0.0.0 `
  --port 35384
```

访问密钥建议通过环境变量提供，避免出现在 shell 历史和进程参数中：

```powershell
$env:MOSSBRIDGE_ACCESS_KEY = "<至少 8 位的访问密钥>"
target\release\mossbridge-server.exe serve --root D:\MossbridgeUpdate --packs-dir D:\MossbridgePacks --port 35384
```

也可以显式传入 `--access-key`，但只建议在临时联调时使用。服务启动日志只显示鉴权是否启用，不会打印密钥。

访问密钥必须是 8–512 位可见 ASCII 字符。配置后，账户登记接受一次性邀请码或服主密钥，整合包接口接受有效设备令牌或服主密钥。账户配置、换绑、设备令牌接口和登录校验不受此密钥限制。服务本身只提供 HTTP，公网部署必须在前面配置 HTTPS 反向代理，否则 Bearer 密钥和设备令牌会以明文经过网络。

接口：

- `GET /v1/packs`：返回整合包目录 JSON。
- `GET /v1/packs/<id>/download`：下载对应的 `.mrpack`。
- `HEAD` 与 `GET` 行为一致，但不返回响应体。

配置了访问密钥后，这两个接口必须携带：

```text
Authorization: Bearer <设备令牌或服主访问密钥>
```

`healthz`、`manifest.json` 和 `files/` 仍然公开，以兼容现有客户端同步协议。整合包目录只接受与目录接口同 scheme、host 和 port 的下载地址，避免 Bearer 密钥被转发到第三方站点。

项目模式（`serve --dir`）只提供发布清单中 `name` 和 `packVersion` 对应的一个整合包。请用相同名称和版本执行 `pack`，将自动生成的文件放到项目的 `packs/` 下并保留文件名。服务还会核对包内的 `modrinth.index.json`。缺包或版本不符时目录为空，历史包仍保存在服务器上，玩家无法通过旧下载地址获取。发布新包后重启 CLI 服务以刷新目录。

独立目录模式（`serve --root ... --packs-dir ...`）仍支持手动提供多个整合包。目录在服务启动时扫描一次，只读取 `--packs-dir` 顶层的普通 `.mrpack` 文件；符号链接、子目录和非 `.mrpack` 文件会被忽略。新增或替换整合包后需要重启服务才能刷新目录。目录为空时接口仍返回有效空列表。

目录条目包含 `id`、`name`、`fileName`、`size`、`sha256` 和 `downloadUrl`。`id` 由文件名稳定生成，整合包内容更新不会改变 `id`；客户端下载后会校验目录给出的 SHA-256。

`--packs-dir` 必须位于 `--root` 发布目录之外，否则服务会拒绝启动，防止整合包通过静态文件路由绕过 Bearer 鉴权。静态文件路由只公开 `manifest.json`、`files/` 和 `.well-known/mossbridge.json`。

## 服务端账户

账户数据目录必须位于发布目录之外，默认是相对当前工作目录的 `.mossbridge-accounts`：

```powershell
$env:MOSSBRIDGE_ACCESS_KEY = "<至少 8 位的登记密钥>"
target\release\mossbridge-server.exe serve `
  --root D:\MossbridgeUpdate `
  --bind 0.0.0.0 `
  --port 35384 `
  --accounts-dir D:\MossbridgeAccounts `
  --account-mode mixed
```

模式：

- `offline`：默认值。游客可以登录，但不能占用已登记的游戏名；已登记设备仍可读取账户资料和皮肤。
- `mixed`：游客和已登记设备都可以登录；但游客不能占用已经登记的游戏名。
- `managed`：只允许持有有效设备令牌的账户，游客登录会被拒绝。该模式必须同时配置 `--access-key`，否则 CLI 拒绝启动。

三种模式都会提供账户登记、资料和皮肤接口；模式只决定登录校验时是否允许游客以及游客能否占用已登记游戏名。

`/v1/session/verify` 返回 `allowed`、`mode`、可选 `account` 和拒绝原因。请求可以携带长期 `deviceToken`，也可以携带登录桥接使用的 `deviceProof`；`deviceProof` 是设备令牌做域分离派生的 UUID v8 证明，不会替代令牌本身。`managed` 模式没有有效凭证时一定返回 `allowed: false`；`offline` 和 `mixed` 接受游客。普通 UUID 不再被误判为证明，桥接只把 UUID v8 作为 Moss 登录证明。

NeoForge 1.21.1 离线服务端可配合 [`server-bridge`](../../server-bridge/README.md) 在登录阶段校验 `deviceProof`，并把 GameProfile 替换为账户的稳定 UUID。启动器不会把原始设备令牌传给游戏进程。

账户目录结构：

```text
MossbridgeAccounts/
  accounts.json
  skins/
    <sha256>.png
```

`accounts.json` 只保存 Argon2id 换绑码哈希、SHA-256 设备令牌哈希和独立的登录证明哈希，不保存换绑码、设备令牌或登录证明明文。条目包含 `accountId`、`playerName`、`playerUuid`、`recoveryHash`、`deviceTokenHash`、`deviceProofHash`、`deviceName`、`skin`、`createdAt` 和 `updatedAt`；`playerUuid` 始终等于稳定的 `accountId`。当前存储格式为版本 2，旧版本账户文件需要重新登记。

接口：

- `GET /v1/accounts/config`：公开账户配置。
- `POST /v1/accounts/enroll`：登记账户；配置访问密钥时使用 `Authorization: Bearer <一次性邀请码或服主访问密钥>`。
- `POST /v1/accounts/rebind`：使用 6 位换绑码换绑设备，公开但严格限速；成功后会立即替换旧设备令牌。
- `GET /v1/accounts/me`：使用设备令牌读取当前账户。
- `PATCH /v1/accounts/me`：使用设备令牌改名，请求体为 `{"playerName":"NewName"}`。
- `PUT /v1/accounts/me/skin?model=classic|slim`：原始 PNG 请求体，上限 256 KiB；只接受 64x64 或 64x32。
- `DELETE /v1/accounts/me/skin`：移除当前皮肤引用。
- `GET /v1/profiles/<name>`：公开账户资料，游戏名大小写不敏感。
- `GET /v1/skins/<sha256>.png`：公开皮肤文件，内容寻址并可长期缓存。
- `POST /v1/session/verify`：登录桥接校验，请求体包含 `deviceToken` 或 `deviceProof`，以及可选 `playerName`。

设备令牌是 64 位十六进制字符串，只在登记或换绑成功时返回一次，客户端应保存到系统凭据库。换绑码由无歧义字符表生成，不包含 `I`、`O`、`0`、`1`；换绑码输入会自动忽略空格、连字符并转为大写。

HTTP 写入限制：JSON 请求体最大 64 KiB，皮肤请求体最大 256 KiB，请求头最大 16 KiB。服务只支持 `Content-Length`，拒绝 `Transfer-Encoding`。皮肤文件按 SHA-256 内容寻址保存；删除账户皮肤会清除引用，并在没有其他账户引用该哈希时删除对应文件。

安全建议：

- 公网部署必须使用 HTTPS 反向代理，并限制管理端对 `accounts.json` 的读取权限。
- 配置 `--access-key`，避免任何人都能登记新游戏名。
- 定期备份 `accounts.json` 和 `skins/`；丢失换绑码后没有邮箱或密码找回流程。
- 皮肤和公开资料对所有人可见，不要上传含隐私内容的图片。
- 当前皮肤由启动器账户中心预览；Minecraft 原版不接受未签名的服务器皮肤属性，游戏内皮肤同步需要后续客户端组件。
- 换绑接口默认按来源 IP 每 15 分钟最多 5 次，并设有全局上限；反向代理后的所有请求可能共享同一个来源 IP。

健康检查：

```text
http://<server>:35384/healthz
```

静态路由只允许读取输出目录中的普通文件，目录列表关闭。账户路由可以写入 `--accounts-dir`。清单使用 `no-cache`；内容寻址文件和皮肤使用 `public, max-age=31536000, immutable`；账户响应、404 和错误响应使用 `no-store`。

旧版本的内容寻址文件不会在每次构建时自动删除，可按需清理 `files/` 下不再被 `manifest.json` 引用的哈希目录。

`--server` 是必填项。`--name`、`--pack-version`、`--minecraft`、加载器版本和外部 URL 都有长度与字符校验；发布前失败会直接退出，不会留下半份输出目录。

## 生成整合包

`pack` 从客户端目录生成 `.mrpack`，并把服务器地址写入 `overrides/.mossbridge/server.json`：

```powershell
target\release\mossbridge-server.exe pack `
  --root D:\MossbridgeClient `
  --out D:\MossbridgePacks `
  --name "Rhyme MC" `
  --pack-version 1.5.1 `
  --minecraft 1.21.1 `
  --loader-kind neoforge `
  --loader-version 21.1.268 `
  --server mc.example.com:35383
```

输出文件为 `<输出目录>/mossbridge-<名称>-<版本>.mrpack`，其中 `files` 为空，客户端文件全部放在 `overrides/`。元数据格式为：

```json
{
  "schemaVersion": 1,
  "server": "mc.example.com:35383",
  "name": "Rhyme MC",
  "autoJoin": true
}
```

客户端识别后会自动使用该地址创建实例，并按 `autoJoin` 决定启动后是否直接进入服务器；安装时 `.mossbridge/` 会被排除，不会写入游戏目录。若希望玩家先进入游戏主界面，在生成时追加 `--no-auto-join`。与 `build` 共用同一套排除规则：存档、日志、截图、`options.txt`、`servers.dat` 和启动器账号文件不会被打包。`pack` 的输出目录必须在源目录之外。

默认服务是 HTTP，适合内网或临时联调。公网部署应在前面加 Nginx/Caddy HTTPS 反向代理；当前清单还没有签名。

## 测试

```powershell
cargo test -p mossbridge-protocol -p mossbridge-server
```

覆盖共享协议、路径冲突、URL 校验、构建、内容寻址、外部链接、篡改修复、HTTP 缓存头、目录列表关闭、公开首页与站点 Logo 路由、账户模式、重名冲突、换绑令牌轮换、皮肤校验和未授权访问。

## Linux systemd

仓库内提供了收紧权限后的服务单元。先把静态二进制安装到 `/opt/mossbridge/mossbridge-server`：

```bash
install -m 755 mossbridge-server /opt/mossbridge/mossbridge-server
install -m 644 mossbridge-update.service /etc/systemd/system/
systemctl daemon-reload
systemctl enable --now mossbridge-update.service
```

服务默认读取 `/opt/mossbridge/public`，监听 `35384`，并把账户数据写入 systemd 管理的 `/var/lib/mossbridge/accounts`，以无登录权限的 `mossbridge` 用户运行。若游戏端口不是 `35383`，需要同步修改 unit 中的 `--port`。`StateDirectory=mossbridge` 会在 `ProtectSystem=strict` 下为该目录提供可写权限。
