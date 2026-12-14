# Mossbridge 服务器账户

本文记录 V1。这里的 `mixed` 指托管账户和游客共存。新版的离线、正版和邀请策略见 [V2 身份与入服](protocol/v2.md)，尚未接入现有账户或游戏桥接。

Mossbridge 的账户不是微软账号的替代品，而是私服自己维护的稳定身份。它解决三件事：

- 改名后服务器仍能认出同一个人；
- 换电脑时不用重新绑定一个新的游戏身份；
- 皮肤归属于账户，而不是归属于某一个临时的离线 UUID。

## 模式

服务端 CLI 通过 `--account-mode` 选择：

- `offline`：接受游客。游客不能占用已登记的游戏名，也没有稳定的服务器账户 UUID。
- `managed`：只接受已完成登记的托管账户；游客不能登录。该模式必须配置 `--access-key`，否则服务端拒绝启动，避免任何人抢注账户。
- `mixed`：托管账户和游客都可以登录。托管账户使用稳定 UUID，游客按原名进入。

三种模式都可以登记账户。想获得稳定 UUID、换绑和皮肤同步的玩家，应在离线/混合模式中登记一个托管账户，而不是只使用游客名。

## 身份与密钥

- `accountId`：服务端生成的随机 UUID，创建后永不改变。
- `playerName`：显示名，可改名；服务端保证大小写不敏感的唯一性。
- `playerUuid`：登录桥接使用的稳定 UUID，始终等于 `accountId`。
- 换绑码：6 位字母数字混合码，只在创建时显示一次。服务端只保存 Argon2id 哈希。
- 设备令牌：64 位十六进制高熵令牌，成功后替换旧令牌。Windows 客户端只保存到 Credential Manager，不写入 `server-accounts.json`。
- 登录证明：从设备令牌做域分离派生，并标记为 UUID v8。服务端单独保存证明哈希，不保存证明本身；泄露 `accounts.json` 不足以伪造登录。

换绑码不是日常登录凭证；它只用于新设备换绑。换绑成功后旧设备令牌立即失效。

## 服务端 API

- `GET /v1/accounts/config`
- `POST /v1/accounts/enroll`
- `POST /v1/accounts/rebind`
- `GET/PATCH /v1/accounts/me`
- `PUT/DELETE /v1/accounts/me/skin`
- `GET /v1/profiles/<name>`
- `GET /v1/skins/<sha256>.png`
- `POST /v1/session/verify`

`/v1/session/verify` 接受 `deviceToken` 或 `deviceProof`。`deviceProof` 是设备令牌的 128 位派生证明，只用于 NeoForge 登录桥接，不替代设备令牌。它是长期有效的 bearer 证明，离线服务器也没有加密登录链路；能抓取登录包或读取游戏参数的人可以重放。这个设计适合受信任的朋友私服，不等同于强认证。

## 登录桥接

NeoForge 1.21.1 离线服务端默认用游戏名计算离线 UUID，改名后数据会换目录。`server-bridge` 只拦截登录阶段：

1. 客户端用设备令牌派生登录证明；
2. 服务端桥接把游戏名和证明提交给本地 CLI；
3. CLI 返回账户的稳定 UUID；
4. 桥接在玩家进入配置阶段前替换 GameProfile。

构建、安装和 JVM 参数见 [`server-bridge/README.md`](../server-bridge/README.md)。

桥接要求服务端 `online-mode=false`，并且服务端进程能访问 CLI。未安装桥接时，账户系统仍可管理资料和皮肤，但离线服务端不会自动使用稳定 UUID，`managed` 模式也会被普通客户端绕过。当前桥接只注入 UUID 和游戏名；Minecraft 原版会拒绝未签名的服务器皮肤属性，因此皮肤目前只在启动器账户中心预览，游戏内同步仍需后续客户端皮肤组件。

## 数据与恢复

账户目录包含 `accounts.json` 和 `skins/`，必须位于发布目录之外。建议定期备份；没有邮箱或密码找回流程。换绑码遗失后只能由服务器管理员处理。当前账户文件格式版本为 2；旧版本文件需要重新登记账户，因为新版分别保存设备令牌哈希和登录证明哈希。

公网部署应在 CLI 前使用 HTTPS 反向代理。设备令牌只由启动器读取并保存在 Windows Credential Manager，不写入游戏命令行或 Java 进程环境；游戏进程只会在 `auth_uuid` 中收到由令牌派生的 128 位登录证明。
