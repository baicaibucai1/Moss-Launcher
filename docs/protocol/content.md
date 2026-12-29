# V2 发布、首页与诊断

[协议与准入](v2.md) · [范围与迁移](README.md) · [分工](tasks.md)

当前代码提供 `ReleaseManifest`、`ReleaseRef`、稳定 owner、只读计划 CLI、展示数据校验和本地诊断预览。[ML-L6](../engineering/ML-L6.md) 已在[隔离玩家服务](../../tools/player-https-test/README.md)实现 `GET /v2/presentation` 和桌面纯文本公告。其余路由、私有存储、应用流程、图片展示及授权上传仍处于设计阶段。V1 的 `/v1/home` 仍为公开 HTML。

## 1. 玩家通过验证后，启动器主动拉取

当前实验只在玩家明确选择查看或刷新时读取公告，不执行下述自动拉取计划。展示数据中的图片引用仅做结构校验。命令交付服务器名称、可见公告标题与正文、可选到期时间，客户端按到期时间移除过期公告。

1. 用户订阅特定来源的渠道。启动器完成发现、核对绑定、选择身份并取得授权会话。开放离线允许显式游客获得受限会话，未登录的匿名请求只能读取公开信息。
2. 会话建立、用户刷新、切换到该实例或启动前，按能力与 scope 拉取下表内容。同实例同账户合并并发请求。展示失败只回退本地内容，不阻塞启动。切换账户、实例或来源后丢弃过期响应。
3. 私有读取先验证账户、会话、scope 和资源归属，再检查 ETag 或返回字节。按来源、服务器、主体、渠道分区缓存。私有 JSON 使用 `Cache-Control: private, no-store`，应用只在当前授权会话内保留快照。注销、过期、撤销即停止展示并清除私有缓存。已安装的本地文件不远程删除。
4. 发布引用未变时不因首页刷新重复哈希整棵游戏目录。显式检查、安装和必要的启动前完整性验证独立运行。后台只预取元数据。下载可执行 Mod 需信任来源和明确的更新许可。

| 路由草案 | scope | 返回内容 |
|---|---|---|
| `GET /v2/channels/{channel}` | `release:read` | `{active,staged,running,maintenance,observedAt}`，前三项为 ReleaseRef 或 null，维护为布尔，观测时间为 UTC Unix 秒或 null |
| `GET /v2/releases/{revision}` | `release:read` | 原始发布清单，限制 2 MiB，按请求主体的可见渠道检查 |
| `GET /v2/objects/{sha256}` | 按引用来源核实 `release:read` 或 `presentation:read` | 只允许读取当前主体可见的清单或展示记录实际引用的对象。知道哈希不能获得访问权 |
| `GET /v2/presentation` | `presentation:read` | 结构化服务器名、图标、封面、公告，JSON 最多 64 KiB |
| `GET /v2/diagnostic-requests` | `diagnostics:read` | 当前主体尚有效的诊断请求，只提供用途和类型，不含路径 |
| `POST /v2/diagnostic-reports` | `diagnostics:write` | 经本机单次授权后上传一份文本，返回 `{reportId,deleteAt}` |
| `DELETE /v2/diagnostic-reports/{reportId}` | `diagnostics:write` | 由原提交者撤回并删除，成功或已删除返回 204 |

`401/403` 时停止读取，私有内容不得改走 V1、公开 CDN、游戏地址或第三方跳转。发布与展示的权限可分开授予。旧的公开网页不接收会话、注入脚本或本地文件 API。认证后的私有首页加载失败时不得以同名公开内容冒充。

## 2. 一份不可变发布（清单和计划已实现）

```json
{
  "protocolVersion": 2,
  "serverId": "7ce348fb-b8b9-4253-9e37-7a54f52f9130",
  "channel": "stable",
  "packVersion": "Season 1",
  "minecraft": "1.21.1",
  "loader": {"kind":"neoForge","version":"21.1.268"},
  "files": [
    {"path":"config/example.txt","size":3,"sha256":"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"}
  ]
}
```

示例文件为三个字节 `abc`，无换行。`packVersion` 只用于展示。`ReleaseManifest::encode()` 生成 `(ReleaseRef, bytes)`，`revision` 是**发布时原始 JSON 字节**的 SHA-256 小写十六进制。发布端原样存取，添加换行或重新排版都会改变摘要。引用来自已授权的渠道响应，清单不能自证来源。下载端先限流，再调用 `ReleaseManifest::verify(bytes, expected_server_id, expected_ref)`。摘要能检测内容变化，发布者依然需要用户信任。

- 渠道名匹配 `[a-z0-9][a-z0-9_-]{0,31}`。`packVersion` 为 1–128 字节，不带首尾空白和控制符。游戏和加载器版本为 1–64 字节，限定 ASCII 字母数字及 `._+-`，还需通过路径校验。原版省略 loader，解析兼容 null。NeoForge 输出 `neoForge`，兼容读取 `neoforge`。
- 清单、loader 和文件项均为有名字段对象，拒绝未知字段。禁止下发任意 URL、启动命令、JVM 参数、脚本和系统目录。游戏与加载器由启动器现有安装流程处理。不能把远程 JAR 视为安全数据。
- 文件只允许 `mods/`、`config/`、`defaultconfigs/`、`resourcepacks/`。按路径校验大小写碰撞、文件与目录重叠、Windows 保留名、穿越和非法字符。最长 1024 字节、64 段、2 万项、单文件 8 GiB、总计 64 GiB。每项的 size 是字节数，sha256 为 64 位小写十六进制。传输和落盘均需核实两者。
- 预览先用 `ManagedFileStore::snapshot(root)` 读取所有权。遇到旧格式只在内存转换，损坏则报错。现有 `load` 可能写回迁移结果，`load_or_recover` 还可能备份损坏文件，均不适合预览。
- `plan_server_release(expected_server_id, &reference, bytes, root, &store, cancel)` 要求调用方提供可信绑定、受信引用、指定实例的游戏根和已读取的所有权快照。只读计算 `owner/reference/manifest/update`，不恢复损坏的状态库，不创建目录，不下载。首次安装、升级与回退均用 `server:v2:<serverId>:<channel>`，来源或渠道变更另行确认。
- `has_changes()` 包含增、改、删。`needs_review()` 独立标记所有权冲突及被用户改过的 Mod，二者可同时为真。配置等受保护差异单独展示，不重复触发更新。用户已有且字节相同的文件保持无主。不同 owner 即使字节相同也不自动移交。

## 3. 从发布到回退（设计）

| 状态 | 维护方与含义 |
|---|---|
| staged | 服主预发布，验证对象和完整清单后才可供预下载，不能改变现用实例 |
| active | 服主原子切换的目标引用，表示希望玩家使用的版本 |
| running | 可信游戏端心跳报告的实际版本。建议每 15 秒报告，超过 45 秒视为未知，不能用 active 猜测 |
| installed | 启动器最后一次成功提交的实例版本。目录扫描、检查和预下载均不推进它 |

示例：当前 A，预发 B，先缓存 B。维护时停止发新入服票，游戏端切换并确认运行 B，再激活 B。若目标与运行版本不同或心跳失效，强制版本模式暂停新票，显示维护或状态未知。服主可重新选择 A，按同一规则回退。服务器回滚、客户端回滚、存档恢复各自独立，禁止由客户端发布覆盖存档。

应用前核对实例 ID、私有游戏根、绑定、渠道、目标引用、所有权快照版本、磁盘空间和游戏进程。共享根拒绝写入。下载到暂存区并校验后获取实例写锁，再次比较预览依据与文件锚点。若发布或本地文件变化，返回 `stale_release` 并重新预览。删除限同一 owner、历史记录有效且内容未被用户修改的普通文件。使用现有事务能力提交文件、所有权和 installed 引用，异常或取消应恢复到同一旧版本。没有文件改动但版本或加载器变化时仍需单独处理元数据。任何冲突都不能标记为完整同步。

## 4. 封面、图标与公告（设计）

```json
{
  "displayName": "星野生存",
  "cover": {"sha256":"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad","mime":"image/png","size":4096,"width":1600,"height":900},
  "announcements": [
    {"id":"season-1","revision":2,"title":"周五开服","body":"可提前下载客户端。","publishedAt":1797206400,"expiresAt":1797811200}
  ]
}
```

这里的图片摘要只演示字段格式，实际下载必须匹配真实图片。`displayName` 沿用发现名称限制。`icon` 与 `cover` 可省略，均只接受 PNG/JPEG，图标不超过 512 KiB 和 512×512，封面不超过 4 MiB 和 4096×2160，宽高和大小均为正。下载后核对类型、摘要、大小、真实尺寸及解码上限，拒绝 SVG、HTML 和外部 URL。用户自选封面或自定义首页优先，选择跟随时才显示服务端素材，缺失则用本地默认明信片。

公告最多 20 条，ID 在快照内唯一，使用渠道名同样的字符规则。revision 为正整数。标题 1–160 字节，正文 1–4096 字节，均为纯文本，正文允许换行，不解释 HTML、Markdown、链接或脚本。时间以 UTC Unix 秒计，`publishedAt <= now < expiresAt` 才展示，可省略 expiresAt。已读键包括服务、主体、公告 ID 和 revision。失效条目不显示，同 ID 新 revision 重新提示。公告永远不触发下载、上传或命令。

## 5. 诊断由用户主动交付（设计）

1. 服务端只发 `{requestId,kind,reason,expiresAt,maxBytes,retentionDays}`，第一版仅允许 `crash_report` 和 `launcher_log_excerpt`。请求有效期至多 24 小时，保留期 1–7 天，原始输入最多 1 MiB，脱敏后最多 min(maxBytes, 256 KiB)。拒绝携带路径、URL、glob、正则、脚本或压缩包要求的请求。
2. 用户先选择是否查看，再从当前实例的本地安全候选中选一份。拒绝链接、重解析点、目录、二进制和越界读取。默认不读取聊天、截图、存档、账户、启动参数、环境变量或整份日志。无法可靠剔除的敏感行整行移除。仅生成 UTF-8 文本。
3. 本地脱敏后显示接收服务来源、用途、保留时间、大小、摘要和**将发送的全部文本**。发送前再确认一次。授权绑定来源、服务器、主体、实例、请求 ID、摘要、有效期及不可变字节，只能消费一次。取消、切换、过期、内容变化均使其失效。拒绝无惩罚，服务器不能借此调整登录或更新权限。
4. 上传用 UTF-8 JSON `{requestId,kind,sha256,text}`，摘要覆盖 text 的 UTF-8 字节。发送预览快照，禁止重新打开源文件或后台重传。服务端先限制传输体积，再校验会话、请求归属、有效期、类型、长度与摘要。按主体和请求去重并限制频率，写入与公开目录隔离的私有存储，使用随机 ID。禁止日志记录正文、令牌和原始路径。
5. 仅授权管理员可查看。过期自动删除，玩家可提前撤回。上传失败需重新确认。拒绝或中止后释放预览。参照 [OWASP 上传控制](https://cheatsheetseries.owasp.org/cheatsheets/File_Upload_Cheat_Sheet.html)。

## 6. 联调验收清单

- 未订阅实例启动时不发 V2 请求。旧首页、现有公开皮肤和 V1 账户互不影响。
- 同一邀请码同时兑换、同名不同大小写同时登记、同票据多次消费，各自至多一次成功。换绑后旧设备失效。离线开放、只许正版、混合三套真实入口分别验证，失败不切换分支。
- 未授权、跨主体、撤销、能力消失、猜中对象摘要和条件缓存命中均无法获取私有内容。
- A → B 的增改删、纯删除、仅受保护差异、用户自装同名 Mod、换渠道、仅元数据更新、断电恢复、游戏运行中更新、B → A 回退均有独立验收。
- 首页素材损坏、过期公告、账户切换、诊断取消、预览后源文件替换、重放授权和到期删除均需覆盖。拒绝诊断后仍可正常获取已授权内容。
