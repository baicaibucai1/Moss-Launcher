# Moss 启动器客户端同步协议

本文记录 V1 公开清单。[V2 服务发现与发布计划](protocol/README.md) 使用独立入口，当前不会自动转换 V1 实例或文件所有权。

- 状态：已实现客户端探测、清单校验、本地差异检查与服务端发布 CLI
- 适用版本：Windows V1
- 清单版本：`schemaVersion: 1`
- 最后更新：2026-12-13

## 1. 目标

启动器不只显示 Minecraft 服务器是否在线，还要主动判断该服务器是否维护了 Moss 启动器客户端文件：

- 支持同步：显示服务器包名称、版本和本地文件差异。
- 常规服务器：没有发现有效 Moss 清单，按普通服务器启动。
- 需要更新：本地缺失或哈希不一致时阻止启动，并显示差异摘要。
- 已同步：清单中的客户端文件全部一致，可以直接启动。

同步检查不安装或执行清单文件。V1 会更新清单缓存，桌面端还可能将服务器元数据写入实例设置。

### 条件请求

更新服务对 `manifest.json` 的原始字节计算 SHA-256，作为带双引号的强 ETag。未变化时以 HTTP 304 返回同一 ETag 和空响应体。客户端只在进程内保留最多 4 份符合该格式、内容摘要匹配的公开清单。带查询参数、凭据、重定向或 `no-store` 的响应不作为新缓存。每次都请求服务器重新验证，网络失败不复用旧清单。命中后仍校验清单和目标服务器，检查本地文件。文件同步以完整文件为单位，不生成二进制补丁。

## 2. 发现清单

客户端先解析用户填写的 Minecraft 服务器地址，再按以下顺序探测：

1. 显式清单 URL（Core/CLI 调试入口，UI 当前不配置）。
2. `https://<host>:<minecraft-port + 1>/manifest.json`
3. 仅回环地址尝试 `http://<host>:<minecraft-port + 1>/manifest.json`
4. `https://<host>/.well-known/mossbridge.json`
5. 仅回环地址尝试 `http://<host>/.well-known/mossbridge.json`

例如 Minecraft 地址为 `mc.example.com:35383`，首选清单地址就是：

```text
https://mc.example.com:35384/manifest.json
```

非回环地址的清单必须使用 HTTPS，此限制也适用于显式清单 URL。连接被拒绝或地址不存在视为“不支持”，不会阻止连接普通服务器。

清单中的 `server` 必须与用户填写的服务器地址一致；只比较主机名和端口，不信任任意网页返回的清单。
`autoJoin` 控制启动后是否直接进入这个服务器，缺省为 `true`。客户端会在同步检查时更新实例设置，实际启动参数由后端按该值生成。

清单请求最多跟随 3 次同主机重定向，禁止跨主机跳转和 HTTPS 降级。更新服务必须监听在 Minecraft 游戏端口的下一个端口，或者通过 `/.well-known/mossbridge.json` 暴露；否则客户端无法发现。

## 3. 清单格式

```json
{
  "schemaVersion": 1,
  "name": "Friends Server",
  "packVersion": "1.5.1",
  "revision": "<64-char SHA-256>",
  "minecraft": "1.21.1",
  "loader": {
    "kind": "neoforge",
    "version": "21.1.268"
  },
  "server": "play.example.com:25565",
  "autoJoin": true,
  "generatedAt": "2026-12-09T06:05:40Z",
  "fileCount": 2,
  "totalBytes": 123456,
  "files": [
    {
      "path": "mods/example.jar",
      "sha256": "<64-char SHA-256>",
      "size": 12345,
      "url": "files/<content-sha256>/mods/example.jar",
      "side": "client"
    },
    {
      "path": "resourcepacks/example.zip",
      "sha256": "<64-char SHA-256>",
      "size": 111111,
      "url": "https://cdn.example.com/packs/example.zip",
      "side": "client"
    }
  ]
}
```

字段约定：

- `revision` 是清单内容摘要，用于识别发布版本。
- `server` 是客户端连接 Minecraft 时使用的公开地址。
- `url` 可以是相对清单地址的路径，也可以是独立的 HTTP(S) 下载地址。
- `side` 支持 `client`、`server`、`both`；客户端只检查 `client` 和 `both`。
- `fileCount` 必须等于 `files` 数组长度。

客户端当前限制清单不超过 2 MiB、文件不超过 20,000 个、单文件不超过 8 GiB、总计不超过 64 GiB，并拒绝：

- 绝对路径、`..`、反斜杠和控制字符。
- Windows 非法字符、保留设备名、结尾空格或点。
- 超过 64 层的路径、大小写冲突路径，以及同一路径同时作为文件和目录。
- 重复路径、无效 SHA-256、非 HTTP(S) 下载地址和带账号凭据的 URL。

## 4. 本地一致性检查

服务器给出的每个客户端文件都会映射到当前实例的游戏根目录：

```text
<game-root>/<manifest.path>
```

切换实例后，同步检查和更新会立即改用该实例的目录；不同服务器的 mods、配置和资源包不会互相覆盖。

检查顺序：

1. 文件不存在：计入“缺失”。
2. 不是普通文件或大小不一致：计入“不一致”。
3. 大小一致但 SHA-256 不一致：计入“不一致”。
4. 全部一致：服务器状态显示“已同步”。

应用更新时，所有权计划可清理已从清单移除、归属同一来源且未修改的受管文件。用户自行添加的文件、受保护文件与其他来源的文件不自动删除。V1 的缺失和不一致统计不等同于应用计划，纯删除可能不会触发更新提示，受保护的差异也可能持续显示。

当状态为“需更新”时，启动按钮会变为“更新客户端”。客户端按清单下载缺失或不一致的文件，逐个校验大小与 SHA-256，并原子替换本地文件。失败时不会留下半截目标文件，重新检查后仍可继续更新。

## 5. 启动规则

| 状态 | UI 标识 | 启动行为 |
|---|---|---|
| 未发现清单 | 常规服务器 | 允许 |
| 清单有效且全部一致 | Moss · 已同步 | 允许 |
| 清单有效但存在差异 | Moss · 需更新 | 阻止启动，提供“更新客户端” |
| 清单有效但检查失败 | 同步检查失败 | 阻止启动，提供“重新检查” |

“支持服务器”只表示服务器提供了可校验的客户端清单，不代表其中的模组可信。模组是未沙箱化的 Java 代码，最终仍由服务器和用户之间的信任关系决定。

## 6. 服务端 CLI

服务端 CLI 是 Moss 启动器项目的正式 Rust 组件，源码、测试和 systemd 单元统一维护在 `tools/server-cli/`。服务端与客户端共享 `mossbridge-protocol` 中的清单模型和校验规则；Linux 发布产物为静态 musl 单文件，不需要 Python 或其他运行时。

Linux 静态构建：

```bash
rustup target add x86_64-unknown-linux-musl
RUSTFLAGS="-C linker=$(rustc --print sysroot)/lib/rustlib/x86_64-unknown-linux-gnu/bin/rust-lld -C link-self-contained=yes" \
cargo build -p mossbridge-server --release --target x86_64-unknown-linux-musl
```

产物是 `target/x86_64-unknown-linux-musl/release/mossbridge-server`。

构建发布目录：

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

外部下载链接：

```json
{
  "mods/large-mod.jar": "https://cdn.example.com/mods/large-mod.jar"
}
```

```powershell
target\release\mossbridge-server.exe build ... --links D:\links.json
```

被映射到外部 URL 的文件仍参与 SHA-256 校验，但不会复制进清单服务器的 `files/` 目录。

清单服务器内部文件使用内容寻址路径：

```text
files/<sha256>/<relative-path>
```

因此同一 URL 的内容永不变化，可以安全使用长期缓存。`manifest.json` 使用 `no-cache`，404 和错误响应使用 `no-store`。

启动只读 HTTP 服务：

```powershell
target\release\mossbridge-server.exe serve `
  --root D:\MossbridgeUpdate `
  --bind 0.0.0.0 `
  --port 35384
```

目录列表默认关闭。构建会先写入内容寻址文件，最后原子替换 `manifest.json`；中途失败不会让正在服务的旧清单消失。公开部署建议增加 HTTPS 反向代理、访问日志和限流。

服务端默认监听明文 HTTP，适合内网或临时联调。公网部署应让发布服务只监听本机或内网地址，由 Nginx/Caddy 终止 HTTPS，并在防火墙中关闭清单端口的公网直连。

服务端 CLI 的自动化测试覆盖清单生成、内容寻址、外部链接校验、路径冲突、篡改修复、缓存头和目录列表关闭：

```bash
cargo test -p mossbridge-protocol -p mossbridge-server
```

详细部署说明见 [`tools/server-cli/README.md`](../tools/server-cli/README.md)。

## 7. 实例创建整合包目录（可选）

实例管理允许用户填写服务端 CLI 地址和访问密钥。CLI 可以额外提供一个 `.mrpack` 目录，供客户端选择并下载：

```text
GET /v1/packs
GET /v1/packs/<id>/download
Authorization: Bearer <访问密钥>
```

目录响应格式：

```json
{
  "schemaVersion": 1,
  "server": "play.example.com:25565",
  "packs": [
    {
      "id": "0123456789abcdef",
      "name": "Rhyme MC",
      "fileName": "Rhyme.mrpack",
      "size": 16952,
      "sha256": "<64-char SHA-256>",
      "downloadUrl": "/v1/packs/0123456789abcdef/download"
    }
  ]
}
```

- 未配置访问密钥时接口可匿名读取；配置后两个接口都必须携带 Bearer 密钥。
- 下载地址必须与目录接口同 scheme、host 和 port，客户端不会把密钥发给第三方域名。
- 客户端会下载 `.mrpack`、校验大小与 SHA-256，再进入整合包识别与安装流程。
- 目录在服务启动时扫描，新建或替换整合包后需要重启 CLI 服务。
- 服务端只发布 `--packs-dir` 顶层的普通 `.mrpack` 文件，符号链接会被忽略。
- `--packs-dir` 必须位于发布目录之外；静态路由只公开清单、内容寻址文件和 well-known 清单，避免绕过 Bearer 鉴权读取整合包。

### 7.1 整合包携带服务器地址

服务端 CLI 的 `pack` 命令会生成带 `overrides/.mossbridge/server.json` 的 `.mrpack`：

```json
{
  "schemaVersion": 1,
  "server": "mc.example.com:35383",
  "name": "Rhyme MC",
  "autoJoin": true
}
```

客户端识别整合包时会读取并校验该文件，把地址和名称展示在识别结果中，并在创建实例时自动填入服务器地址，无需用户再次输入。`autoJoin` 缺省为 `true`；服务器设为 `false` 时，Minecraft 会启动到主界面，不会传入 `--quickPlayMultiplayer`。来自 `/v1/packs` 的下载还会使用目录响应的 `server` 字段作为回退，因此没有内嵌元数据的标准 `.mrpack` 也能从受支持的服务器自动获得地址。

`.mossbridge/` 不会被安装到游戏目录；它只用于整合包识别和实例配置。服务端生成示例：

```powershell
mossbridge-server pack `
  --root D:\MossbridgeClient `
  --out D:\MossbridgePacks `
  --pack-version 1.5.1 `
  --server mc.example.com:35383
```

若服务器希望玩家先进入游戏主界面，再手工选择服务器：

```powershell
mossbridge-server pack ... --no-auto-join
```

完整参数见 [`tools/server-cli/README.md`](../tools/server-cli/README.md)。

## 8. 当前边界

- 还没有清单签名；HTTPS 和“服务器地址必须匹配”是当前主要信任边界。
- V1 包安装与服务器同步使用不同的文件所有者，跨来源时会保留冲突。
- HTTP 清单只允许本机回环，远程部署需提供 HTTPS 入口。
- HTTP 原型适合内网或临时联调，不应作为长期公网方案。
